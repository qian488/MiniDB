//! M2 验收：10 万行 + 8 帧 buffer pool（强制淘汰），重开后内容逐字节一致。

use std::collections::HashMap;
use std::path::PathBuf;

use minidb::common::rid::Rid;
use minidb::heap::TableHeap;
use minidb::record::format::{Tuple, Value};
use minidb::record::schema::{Column, DataType, Schema};
use minidb::storage::buffer_pool::BufferPool;
use minidb::storage::pager::Pager;

const ROWS: usize = 100_000;
const FRAMES: usize = 8;

fn temp_path(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("minidb_it_{tag}_{}_{}.db", std::process::id(), nanos))
}

fn schema() -> Schema {
    Schema::new(vec![
        Column::new("id", DataType::Int).primary_key(),
        Column::new("name", DataType::Text),
        Column::new("score", DataType::Real),
        Column::new("active", DataType::Bool),
    ])
    .unwrap()
}

fn make_row(schema: &Schema, i: usize) -> Vec<u8> {
    Tuple::new(vec![
        Value::Int(i as i64),
        Value::Text(format!("user-{i:07}")),
        Value::Real(i as f64 * 0.5),
        Value::Bool(i.is_multiple_of(2)),
    ])
    .encode(schema)
    .unwrap()
}

#[test]
fn hundred_thousand_rows_survive_reopen() {
    let path = temp_path("100k");
    let schema = schema();
    let mut expected: HashMap<Rid, Vec<u8>> = HashMap::with_capacity(ROWS);
    let first_page;

    {
        let pool = BufferPool::new(Pager::open_or_create(&path).unwrap(), FRAMES).unwrap();
        let mut heap = TableHeap::create(&pool).unwrap();
        first_page = heap.first_page();

        for i in 0..ROWS {
            let bytes = make_row(&schema, i);
            let rid = heap.insert(&pool, &bytes).unwrap();
            expected.insert(rid, bytes);
        }

        let stats = pool.stats();
        assert!(stats.evictions > 0, "8 帧装千余页必然发生淘汰: {stats:?}");
        assert!(stats.writes > 0, "淘汰脏页必须写回: {stats:?}");
        assert_eq!(stats.reads, 0, "纯插入不应触发磁盘读: {stats:?}");
        assert_eq!(pool.pinned_frames(), 0, "所有 guard 都应释放 pin");

        let pages = heap.page_chain_len(&pool).unwrap();
        assert!(pages > 500, "10 万行应跨至少 500 页，实际 {pages}");
    }

    {
        let pool = BufferPool::new(Pager::open_or_create(&path).unwrap(), FRAMES).unwrap();
        let heap = TableHeap::open(&pool, first_page).unwrap();
        assert_eq!(heap.first_page(), first_page);

        let mut seen = 0usize;
        let count = heap
            .scan(&pool, |rid, bytes| {
                let exp = expected
                    .get(&rid)
                    .unwrap_or_else(|| panic!("扫描出未知 RID: {rid}"));
                assert_eq!(bytes, &exp[..], "RID {rid} 内容不一致");
                seen += 1;
                Ok(())
            })
            .unwrap();

        assert_eq!(count, ROWS);
        assert_eq!(seen, ROWS);
        assert_eq!(pool.pinned_frames(), 0);
        assert!(
            pool.stats().reads > 0,
            "重开后扫描必然从磁盘读页: {:?}",
            pool.stats()
        );

        // 抽样解码，确认 header 与列值都对
        for probe in [0usize, 1, 999, ROWS / 2, ROWS - 1] {
            let bytes = make_row(&schema, probe);
            let tuple = Tuple::decode(&schema, &bytes).unwrap();
            assert_eq!(tuple.values[0], Value::Int(probe as i64));
            assert_eq!(
                tuple.values[1],
                Value::Text(format!("user-{probe:07}"))
            );
        }
    }

    let _ = std::fs::remove_file(&path);
}

#[test]
fn random_reads_thrash_the_pool_correctly() {
    let path = temp_path("random");
    let schema = schema();
    let mut rids = Vec::new();

    {
        let pool = BufferPool::new(Pager::open_or_create(&path).unwrap(), FRAMES).unwrap();
        let mut heap = TableHeap::create(&pool).unwrap();
        for i in 0..5_000 {
            rids.push(heap.insert(&pool, &make_row(&schema, i)).unwrap());
        }
    }

    let pool = BufferPool::new(Pager::open_or_create(&path).unwrap(), FRAMES).unwrap();
    let heap = TableHeap::open(&pool, rids[0].page_id).unwrap();

    // 伪随机读，务必跨页、反复把页挤出缓存
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    for _ in 0..20_000 {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let idx = (state >> 33) as usize % rids.len();
        let bytes = heap.get(&pool, rids[idx]).unwrap().unwrap();
        assert_eq!(bytes, make_row(&schema, idx), "RID {} 读错", rids[idx]);
    }

    assert_eq!(pool.pinned_frames(), 0);
    let _ = std::fs::remove_file(&path);
}
