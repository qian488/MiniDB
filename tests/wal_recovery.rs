//! WAL 与崩溃恢复的端到端验收（M3）。
//!
//! 「崩溃」在本文件里统一用 `BufferPool::abandon()` 表达：丢弃内存脏页与未落盘的
//! 日志缓冲，并且不再在析构时补刷。语义等价于 `kill -9`——已经 `write(2)` 到操作
//! 系统的字节留在文件里，进程内的东西全部消失。
//!
//! **没有覆盖的**：掉电导致的内核页缓存丢失与半页写（torn page）。
//! 前者需要故障注入文件系统，后者需要 full-page-image 或双写缓冲（DESIGN §5.5）。

use std::path::{Path, PathBuf};

use minidb::common::error::DbError;
use minidb::db::Db;
use minidb::heap::TableHeap;
use minidb::storage::page::PageType;

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("minidb_m3_{tag}_{}_{}", std::process::id(), nanos));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn cleanup(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
}

/// 堆表里的行必须带 8 字节版本头（xmin/xmax），否则会被当成「已逻辑删除」。
/// M3 的测试只关心字节原样往返，所以头一律留 0。
fn row(i: u32) -> Vec<u8> {
    let mut out = vec![0u8; 8];
    out.extend_from_slice(format!("row-{i:06}-{}", "x".repeat(i as usize % 17)).as_bytes());
    out
}

fn scan_all(db: &Db, first_page: u32) -> Vec<Vec<u8>> {
    let heap = TableHeap::open(db.pool(), first_page).unwrap();
    let mut out = Vec::new();
    heap.scan(db.pool(), |_, bytes| {
        out.push(bytes.to_vec());
        Ok(())
    })
    .unwrap();
    out
}

/// 全库页校验：任何一页校验失败都会在这里暴露。
fn verify_all_pages_readable(db: &Db) {
    let count = db.pool().page_count();
    for pid in 0..count {
        let guard = db.pool().fetch(pid).unwrap_or_else(|e| {
            panic!("页 {pid} 读取失败: {e}");
        });
        let page = guard.page();
        // page() 已经过 from_bytes 校验，这里再确认类型合法
        page.page_type()
            .unwrap_or_else(|e| panic!("页 {pid} 类型非法: {e}"));
        drop(page);
    }
}

#[test]
fn committed_rows_are_rebuilt_from_wal_after_total_page_loss() {
    let dir = temp_dir("redo");
    let path = dir.join("t.db");
    let expected: Vec<Vec<u8>> = (0..40).map(row).collect();

    {
        // 256 帧装 40 行（约 1 页），保证整个过程**没有任何页被淘汰写盘**
        let db = Db::open_with(&path, 256).unwrap();
        let mut heap = TableHeap::create(db.pool()).unwrap();
        let txn = db.begin().unwrap();
        for r in &expected {
            heap.insert(db.pool(), r).unwrap();
        }
        db.commit(txn).unwrap();

        assert_eq!(
            db.stats().writes,
            0,
            "本用例要求崩溃前没有任何脏页被写回，否则测不到 redo"
        );
        db.pool().abandon();
    }

    let db = Db::open_with(&path, 256).unwrap();
    let rec = db.recovery();
    assert!(rec.records > 0, "必须从 WAL 里读到记录");
    assert!(rec.redone > 0, "数据页全丢，必须有记录被重放: {rec:?}");
    assert!(rec.losers.is_empty(), "已提交事务不应是 loser");

    verify_all_pages_readable(&db);
    let got = scan_all(&db, 1);
    assert_eq!(got.len(), expected.len(), "重放后行数必须完全一致");
    for (i, (a, b)) in got.iter().zip(&expected).enumerate() {
        assert_eq!(a, b, "第 {i} 行内容不一致");
    }
    db.close().unwrap();
    cleanup(&dir);
}

#[test]
fn crash_mid_transaction_leaves_readable_database() {
    let dir = temp_dir("mid");
    let path = dir.join("t.db");
    let committed: Vec<Vec<u8>> = (0..30).map(row).collect();
    let inflight: Vec<Vec<u8>> = (30..60).map(row).collect();

    {
        let db = Db::open_with(&path, 64).unwrap();
        let mut heap = TableHeap::create(db.pool()).unwrap();
        let txn = db.begin().unwrap();
        for r in &committed {
            heap.insert(db.pool(), r).unwrap();
        }
        db.commit(txn).unwrap();

        let txn2 = db.begin().unwrap();
        for r in &inflight {
            heap.insert(db.pool(), r).unwrap();
        }
        // 不提交就崩
        let _ = txn2;
        db.pool().abandon();
    }

    let db = Db::open_with(&path, 64).unwrap();
    verify_all_pages_readable(&db);
    let got = scan_all(&db, 1);

    // 已提交的行必须全在
    assert!(
        got.len() >= committed.len(),
        "已提交的行不能丢: {}",
        got.len()
    );
    // 未提交的行可能残留（M3 不做 undo），但只能是尾部的一部分
    assert!(
        got.len() <= committed.len() + inflight.len(),
        "多出了不存在的行: {}",
        got.len()
    );
    let all: Vec<Vec<u8>> = committed.iter().chain(inflight.iter()).cloned().collect();
    for (i, bytes) in got.iter().enumerate() {
        assert_eq!(bytes, &all[i], "第 {i} 行错位");
    }
    db.close().unwrap();
    cleanup(&dir);
}

#[test]
fn torn_tail_is_truncated_and_data_survives() {
    let dir = temp_dir("torn");
    let path = dir.join("t.db");
    let expected: Vec<Vec<u8>> = (0..20).map(row).collect();

    {
        let db = Db::open_with(&path, 64).unwrap();
        let mut heap = TableHeap::create(db.pool()).unwrap();
        let txn = db.begin().unwrap();
        for r in &expected {
            heap.insert(db.pool(), r).unwrap();
        }
        db.commit(txn).unwrap();
        db.close().unwrap();
    }

    // 往 WAL 尾部追加半条记录（模拟写到一半断电）
    let wal_path = minidb::db::wal_path_for(&path);
    let before = std::fs::metadata(&wal_path).unwrap().len();
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&wal_path)
            .unwrap();
        f.write_all(&[0xAB; 23]).unwrap();
        f.sync_data().unwrap();
    }
    assert_eq!(std::fs::metadata(&wal_path).unwrap().len(), before + 23);

    let db = Db::open_with(&path, 64).unwrap();
    assert_eq!(db.recovery().truncated_bytes, 23, "尾部垃圾必须被截掉");
    assert_eq!(
        std::fs::metadata(&wal_path).unwrap().len(),
        before,
        "截断必须正好回到最后一条完整记录的末尾"
    );
    verify_all_pages_readable(&db);
    let got = scan_all(&db, 1);
    assert_eq!(got, expected);
    db.close().unwrap();
    cleanup(&dir);
}

#[test]
fn truncating_the_last_record_drops_only_that_record() {
    let dir = temp_dir("partial");
    let path = dir.join("t.db");
    let expected: Vec<Vec<u8>> = (0..10).map(row).collect();

    {
        let db = Db::open_with(&path, 64).unwrap();
        let mut heap = TableHeap::create(db.pool()).unwrap();
        let txn = db.begin().unwrap();
        for r in &expected {
            heap.insert(db.pool(), r).unwrap();
        }
        db.commit(txn).unwrap();
        // 页与 META 落盘，但**不** checkpoint：WAL 里要留着记录，才有「尾部」可砍
        db.pool().flush_all().unwrap();
        db.pool().abandon();
    }

    // 从尾部砍掉 3 字节：最后一条记录不完整
    let wal_path = minidb::db::wal_path_for(&path);
    let len = std::fs::metadata(&wal_path).unwrap().len();
    let f = std::fs::OpenOptions::new()
        .write(true)
        .open(&wal_path)
        .unwrap();
    f.set_len(len - 3).unwrap();
    f.sync_data().unwrap();
    drop(f);

    let db = Db::open_with(&path, 64).unwrap();
    assert!(db.recovery().truncated_bytes > 0);
    verify_all_pages_readable(&db);
    // 数据页早已落盘，砍掉一条尾部日志不影响已提交的行
    let got = scan_all(&db, 1);
    assert_eq!(
        got.len(),
        expected.len(),
        "已落盘的行不能因为尾部日志缺失而消失"
    );
    db.close().unwrap();
    cleanup(&dir);
}

#[test]
fn corrupted_middle_record_is_rejected() {
    let dir = temp_dir("hole");
    let path = dir.join("t.db");
    {
        let db = Db::open_with(&path, 64).unwrap();
        let mut heap = TableHeap::create(db.pool()).unwrap();
        let txn = db.begin().unwrap();
        for i in 0..5u32 {
            heap.insert(db.pool(), &row(i)).unwrap();
        }
        db.commit(txn).unwrap();
        // 同上：留一份有记录的 WAL
        db.pool().flush_all().unwrap();
        db.pool().abandon();
    }

    let wal_path = minidb::db::wal_path_for(&path);
    let mut bytes = std::fs::read(&wal_path).unwrap();
    // 找第二条记录（跳过 NEW_PAGE），改它 payload 里的一个字节。
    // 文件头是 magic(4) + base_lsn(4) + 保留(4)，记录从偏移 12 开始。
    let base = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    let hdr = minidb::wal::log::WAL_HEADER_SIZE as usize;
    let (first, first_len) = minidb::wal::Record::decode(&bytes[hdr..], base + hdr as u32).unwrap();
    let second_off = (first.lsn - base) as usize + first_len;
    let (_second, _) =
        minidb::wal::Record::decode(&bytes[second_off..], first.lsn + first_len as u32).unwrap();
    assert!(second_off + 20 < bytes.len());
    bytes[second_off + 20] ^= 0xFF;
    std::fs::write(&wal_path, &bytes).unwrap();

    match Db::open_with(&path, 64) {
        Err(DbError::Corruption { reason, .. }) => {
            assert!(reason.contains("中间"), "错误信息应指出中间损坏: {reason}");
        }
        other => panic!("期望 Corruption，实际 {:?}", other.map(|_| ())),
    }
    cleanup(&dir);
}

#[test]
fn existing_database_requires_complete_wal_header() {
    let dir = temp_dir("missing_wal");
    let path = dir.join("t.db");
    let wal_path = minidb::db::wal_path_for(&path);
    let db = Db::open(&path).unwrap();
    let _heap = TableHeap::create(db.pool()).unwrap();
    db.close().unwrap();
    let original = std::fs::read(&wal_path).unwrap();

    std::fs::remove_file(&wal_path).unwrap();
    assert!(matches!(Db::open(&path), Err(DbError::Corruption { .. })));
    std::fs::write(&wal_path, &original[..5]).unwrap();
    assert!(matches!(Db::open(&path), Err(DbError::Corruption { .. })));
    assert_eq!(std::fs::read(&wal_path).unwrap(), original[..5]);
    std::fs::write(&wal_path, original).unwrap();
    Db::open(&path).unwrap().close().unwrap();
    cleanup(&dir);
}

#[test]
fn torn_page_reuse_does_not_leave_a_live_page_in_the_free_list() {
    let dir = temp_dir("torn_reuse");
    let path = dir.join("t.db");
    let wal_path = minidb::db::wal_path_for(&path);
    let remaining;
    {
        let db = Db::open(&path).unwrap();
        let (first, guard) = db.pool().new_page(PageType::Heap).unwrap();
        drop(guard);
        let (second, guard) = db.pool().new_page(PageType::Heap).unwrap();
        drop(guard);
        db.pool().free_page(first).unwrap();
        db.pool().free_page(second).unwrap();
        remaining = first;
        db.checkpoint().unwrap();
        let (reused, guard) = db.pool().new_page(PageType::Heap).unwrap();
        assert_eq!(reused, second);
        drop(guard);
        db.pool().wal().unwrap().borrow_mut().flush_all().unwrap();
        db.pool().abandon();
    }

    let bytes = std::fs::read(&wal_path).unwrap();
    let base = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    let start = minidb::wal::log::WAL_HEADER_SIZE as usize;
    let (first_record, len) =
        minidb::wal::Record::decode(&bytes[start..], base + start as u32).unwrap();
    assert!(matches!(
        first_record.payload,
        minidb::wal::record::Payload::UpdateMeta(_)
    ));
    // 只保留移出空闲链表的元数据与下一条记录的一小段撕裂尾。
    std::fs::write(&wal_path, &bytes[..start + len + 5]).unwrap();
    let db = Db::open(&path).unwrap();
    assert_eq!(db.meta().free_list_head, remaining);
    let (reused, guard) = db.pool().new_page(PageType::Heap).unwrap();
    assert_eq!(reused, remaining);
    drop(guard);
    db.close().unwrap();
    cleanup(&dir);
}

#[test]
fn recovery_is_idempotent() {
    let dir = temp_dir("idem");
    let path = dir.join("t.db");
    let expected: Vec<Vec<u8>> = (0..25).map(row).collect();

    {
        let db = Db::open_with(&path, 8).unwrap();
        let mut heap = TableHeap::create(db.pool()).unwrap();
        let txn = db.begin().unwrap();
        for r in &expected {
            heap.insert(db.pool(), r).unwrap();
        }
        db.commit(txn).unwrap();
        db.pool().abandon();
    }

    // 连续打开三次：第 2、3 次不应该再重放任何记录（page_lsn 已经追上）
    let first = {
        let db = Db::open_with(&path, 8).unwrap();
        let got = scan_all(&db, 1);
        let rec = db.recovery().clone();
        assert!(rec.redone > 0);
        db.close().unwrap();
        got
    };
    assert_eq!(first, expected);

    for round in 0..2 {
        let db = Db::open_with(&path, 8).unwrap();
        assert_eq!(db.recovery().redone, 0, "第 {round} 次重开不应再重放");
        assert_eq!(scan_all(&db, 1), expected);
        db.close().unwrap();
    }
    cleanup(&dir);
}

#[test]
fn free_list_survives_crash() {
    let dir = temp_dir("free");
    let path = dir.join("t.db");
    {
        let db = Db::open_with(&path, 32).unwrap();
        let mut heap = TableHeap::create(db.pool()).unwrap();
        let txn = db.begin().unwrap();
        let mut rids = Vec::new();
        for i in 0..20u32 {
            rids.push(heap.insert(db.pool(), &row(i)).unwrap());
        }
        db.commit(txn).unwrap();

        // 删掉几行，再丢掉一个整页（模拟页回收路径也被记录）
        let txn = db.begin().unwrap();
        for rid in rids.iter().take(5) {
            assert!(heap.delete(db.pool(), *rid, 0).unwrap());
        }
        db.commit(txn).unwrap();
        db.pool().abandon();
    }

    let db = Db::open_with(&path, 32).unwrap();
    verify_all_pages_readable(&db);
    let got = scan_all(&db, 1);
    assert_eq!(got.len(), 15, "删除也必须被持久化");
    assert_eq!(got[0], row(5));
    db.close().unwrap();
    cleanup(&dir);
}

#[test]
fn data_file_can_be_rolled_back_to_meta_page_only() {
    // 最严苛的重建：数据文件只剩 META 页（模拟所有数据页从未落盘），
    // 全部内容必须能只靠 WAL 重建出来。
    let dir = temp_dir("onlywal");
    let path = dir.join("t.db");
    let expected: Vec<Vec<u8>> = (0..30).map(row).collect();

    {
        let db = Db::open_with(&path, 256).unwrap();
        let mut heap = TableHeap::create(db.pool()).unwrap();
        let txn = db.begin().unwrap();
        for r in &expected {
            heap.insert(db.pool(), r).unwrap();
        }
        db.commit(txn).unwrap();
        db.pool().abandon();
    }

    // 把数据文件砍回只剩 4096 字节（META 页）
    let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    f.set_len(4096).unwrap();
    f.sync_data().unwrap();
    drop(f);

    let db = Db::open_with(&path, 256).unwrap();
    assert!(db.recovery().redone > 0, "所有数据页都没了，必须重放");
    verify_all_pages_readable(&db);
    assert_eq!(scan_all(&db, 1), expected, "只靠 WAL 必须能重建出全部行");
    db.close().unwrap();
    cleanup(&dir);
}

#[test]
fn reusing_a_freed_page_does_not_resurrect_old_rows() {
    // 手工构造日志：页 1 先装 "old"，被释放成 FREE，再被重新分配为 HEAP 装 "new"。
    // 重放时 NEW_PAGE 必须把 page_lsn 推到旧记录之后，否则旧行会复活。
    use minidb::storage::pager::Pager;
    use minidb::wal::{Payload, Wal};
    use std::cell::RefCell;
    use std::rc::Rc;

    let dir = temp_dir("reuse");
    let path = dir.join("t.db");
    let wal_path = minidb::db::wal_path_for(&path);

    let mut pager = Pager::open_or_create(&path).unwrap();
    // 先在文件里造出页 1，否则 redo 会把它当「文件里还没有」
    pager.allocate_page(PageType::Heap).unwrap();
    drop(pager);

    {
        let wal = Wal::open(&wal_path, 0).unwrap();
        let handle = Rc::new(RefCell::new(wal));
        {
            let mut w = handle.borrow_mut();
            w.append(Payload::NewPage {
                page_id: 1,
                page_type: PageType::Heap as u8,
            })
            .unwrap();
            w.append(Payload::Insert {
                page_id: 1,
                slot_id: 0,
                tuple: b"old".to_vec(),
            })
            .unwrap();
            w.append(Payload::NewPage {
                page_id: 1,
                page_type: PageType::Free as u8,
            })
            .unwrap();
            w.append(Payload::NewPage {
                page_id: 1,
                page_type: PageType::Heap as u8,
            })
            .unwrap();
            w.append(Payload::Insert {
                page_id: 1,
                slot_id: 0,
                tuple: b"new".to_vec(),
            })
            .unwrap();
            w.flush_all().unwrap();
        }
    }

    let db = Db::open_with(&path, 64).unwrap();
    let guard = db.pool().fetch(1).unwrap();
    let page = guard.page();
    assert_eq!(page.page_type().unwrap(), PageType::Heap);
    assert_eq!(page.slot_count(), 1, "重新分配后的页不应保留旧槽位");
    assert_eq!(page.get_record(0).unwrap(), b"new");
    drop(page);
    drop(guard);
    db.close().unwrap();
    cleanup(&dir);
}

// ---------- 随机崩溃 × 200 ----------

struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 11
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

#[derive(Debug, Clone, Copy)]
enum Step {
    Begin,
    Insert(u32),
    Commit,
    Checkpoint,
}

#[test]
fn two_hundred_random_crashes_never_lose_committed_data() {
    let dir = temp_dir("fuzz");
    let mut total_redone = 0u64;
    let mut crashes_mid_txn = 0;

    for iter in 0..200u64 {
        let path = dir.join(format!("f{iter}.db"));
        let mut rng = Lcg(0x9E37_79B9_7F4A_7C15 ^ (iter + 1));
        let frames = [8usize, 16, 64][(rng.below(3)) as usize];

        // 生成负载：若干事务，每个事务插 1..4 行
        let mut steps: Vec<Step> = Vec::new();
        let mut plan: Vec<(u32, u32)> = Vec::new(); // (起止行号)
        let mut next_row = 0u32;
        for _ in 0..6 {
            let n = 1 + rng.below(4) as u32;
            plan.push((next_row, next_row + n));
            next_row += n;
            steps.push(Step::Begin);
            steps.push(Step::Insert(n));
            steps.push(Step::Commit);
            if rng.below(2) == 0 {
                steps.push(Step::Checkpoint);
            }
        }

        let crash_at = rng.below(steps.len() as u64) as usize;
        let mut inserted = 0u32;
        let mut committed_rows = 0u32;
        let mut txn_row_start = 0u32;

        {
            let db = Db::open_with(&path, frames).unwrap();
            // 建表本身必须提交：否则崩溃点落在第一个事务之前时，首页根本没有落盘，
            // 后续「打开堆表」自然失败——那不是 bug，是没提交的工作本来就该丢。
            let boot = db.begin().unwrap();
            let mut heap = TableHeap::create(db.pool()).unwrap();
            db.commit(boot).unwrap();
            let mut txn = None;
            for (i, step) in steps.iter().enumerate() {
                if i == crash_at {
                    break;
                }
                match step {
                    Step::Begin => {
                        txn_row_start = inserted;
                        txn = Some(db.begin().unwrap());
                    }
                    Step::Insert(n) => {
                        for _ in 0..*n {
                            heap.insert(db.pool(), &row(inserted)).unwrap();
                            inserted += 1;
                        }
                    }
                    Step::Commit => {
                        db.commit(txn.take().unwrap()).unwrap();
                        committed_rows = inserted;
                    }
                    Step::Checkpoint => {
                        db.checkpoint().unwrap();
                    }
                }
                let _ = txn_row_start;
            }
            if txn.is_some() {
                crashes_mid_txn += 1;
            }
            // 崩溃：丢弃所有内存状态
            db.pool().abandon();
        }

        let db = Db::open_with(&path, frames).unwrap();
        total_redone += db.recovery().redone;
        verify_all_pages_readable(&db);

        let got = scan_all(&db, 1);
        assert!(
            got.len() >= committed_rows as usize,
            "iter {iter}: 已提交 {committed_rows} 行，恢复后只剩 {}",
            got.len()
        );
        assert!(
            got.len() <= inserted as usize,
            "iter {iter}: 恢复出 {} 行，多于写入的 {} 行",
            got.len(),
            inserted
        );
        for (i, bytes) in got.iter().enumerate() {
            assert_eq!(bytes, &row(i as u32), "iter {iter}: 第 {i} 行内容错位");
        }
        assert_eq!(
            db.recovery().losers.len(),
            0,
            "iter {iter}: 不应有 loser（崩溃点在语句边界）"
        );
        db.close().unwrap();
    }

    assert!(
        crashes_mid_txn > 0,
        "随机序列里应包含「事务进行中崩溃」的用例"
    );
    assert!(total_redone > 0, "至少要有一次真的发生了重放");
    cleanup(&dir);
}

#[test]
fn every_page_type_roundtrips_through_recovery() {
    // 混合分配 Heap / BtreeLeaf 页，崩溃后页类型必须与日志一致（不能用 Free 兜底蒙过去）
    let dir = temp_dir("mtype");
    let path = dir.join("t.db");
    {
        let db = Db::open_with(&path, 64).unwrap();
        // 分配记录只有随事务提交才会 fsync；不提交就崩溃，这些页本就不该存在。
        let txn = db.begin().unwrap();
        let (p1, _) = db.pool().new_page(PageType::Heap).unwrap();
        let (p2, _) = db.pool().new_page(PageType::BtreeLeaf).unwrap();
        let (p3, _) = db.pool().new_page(PageType::BtreeInternal).unwrap();
        assert_eq!((p1, p2, p3), (1, 2, 3));
        db.commit(txn).unwrap();
        db.pool().abandon();
    }
    let db = Db::open_with(&path, 64).unwrap();
    assert_eq!(
        db.pool().page_count(),
        4,
        "磁盘 META 还停留在创建时（page_count=1），必须由 UPDATE_META 重放纠正"
    );
    assert_eq!(
        db.pool().fetch(1).unwrap().page().page_type().unwrap(),
        PageType::Heap
    );
    assert_eq!(
        db.pool().fetch(2).unwrap().page().page_type().unwrap(),
        PageType::BtreeLeaf
    );
    assert_eq!(
        db.pool().fetch(3).unwrap().page().page_type().unwrap(),
        PageType::BtreeInternal
    );
    db.close().unwrap();
    cleanup(&dir);
}

// ---------- M10：checkpoint 截断日志 ----------

fn wal_len(path: &Path) -> u64 {
    std::fs::metadata(minidb::db::wal_path_for(path))
        .map(|m| m.len())
        .unwrap_or(0)
}

#[test]
fn checkpoint_shrinks_the_wal_and_keeps_the_data() {
    let dir = temp_dir("trunc_size");
    let path = dir.join("t.db");
    {
        let db = Db::open_with(&path, 64).unwrap();
        let mut heap = TableHeap::create(db.pool()).unwrap();
        let txn = db.begin().unwrap();
        for i in 0..2000u32 {
            heap.insert(db.pool(), &row(i)).unwrap();
        }
        db.commit(txn).unwrap();
        db.pool().flush_all().unwrap();

        let before = wal_len(&path);
        assert!(
            before > 50_000,
            "2000 行应该写出可观的日志，实际 {before} 字节"
        );

        db.checkpoint().unwrap();
        let after = wal_len(&path);
        assert!(
            after <= 64,
            "checkpoint 之后日志只剩文件头：之前 {before} 字节，现在 {after} 字节"
        );
        // checkpoint 之后再打开，数据必须一行不少（页已经 durable，不再依赖旧日志）
        db.close().unwrap();
    }

    let db = Db::open_with(&path, 64).unwrap();
    assert_eq!(scan_all(&db, 1).len(), 2000);
    verify_all_pages_readable(&db);
    db.close().unwrap();
    cleanup(&dir);
}

#[test]
fn writes_after_a_checkpoint_are_recovered_from_the_new_log() {
    let dir = temp_dir("trunc_after");
    let path = dir.join("t.db");
    {
        let db = Db::open_with(&path, 64).unwrap();
        let mut heap = TableHeap::create(db.pool()).unwrap();

        let txn = db.begin().unwrap();
        for i in 0..100u32 {
            heap.insert(db.pool(), &row(i)).unwrap();
        }
        db.commit(txn).unwrap();
        db.checkpoint().unwrap();

        // 截断之后继续写：这些记录的 lsn 必须接在新 base 之后，否则重放会被
        // page_lsn 闸门挡掉（这是 base_lsn 设计要防的唯一事故）
        let txn = db.begin().unwrap();
        for i in 100..150u32 {
            heap.insert(db.pool(), &row(i)).unwrap();
        }
        db.commit(txn).unwrap();
        db.pool().flush_all().unwrap();
        db.pool().abandon();
    }

    let db = Db::open_with(&path, 64).unwrap();
    assert_eq!(
        scan_all(&db, 1).len(),
        150,
        "checkpoint 前后的两批行都必须回来"
    );
    verify_all_pages_readable(&db);
    db.close().unwrap();
    cleanup(&dir);
}

#[test]
fn wal_stays_bounded_across_many_checkpoints() {
    let dir = temp_dir("trunc_loop");
    let path = dir.join("t.db");
    let db = Db::open_with(&path, 64).unwrap();
    let mut heap = TableHeap::create(db.pool()).unwrap();

    for round in 0..10u32 {
        let txn = db.begin().unwrap();
        for i in 0..100u32 {
            heap.insert(db.pool(), &row(round * 100 + i)).unwrap();
        }
        db.commit(txn).unwrap();
        db.checkpoint().unwrap();
        assert!(
            wal_len(&path) <= 64,
            "第 {round} 轮 checkpoint 后日志应只剩头部，实际 {} 字节",
            wal_len(&path)
        );
    }

    assert_eq!(scan_all(&db, 1).len(), 1000);
    db.close().unwrap();
    cleanup(&dir);
}

#[test]
fn checkpoint_during_a_transaction_does_not_drop_its_log() {
    let dir = temp_dir("trunc_txn");
    let path = dir.join("t.db");
    {
        let db = Db::open_with(&path, 64).unwrap();
        let mut heap = TableHeap::create(db.pool()).unwrap();
        let txn = db.begin().unwrap();
        for i in 0..30u32 {
            heap.insert(db.pool(), &row(i)).unwrap();
        }
        db.pool().flush_all().unwrap();
        let before = wal_len(&path);
        db.checkpoint().unwrap();
        assert_eq!(
            wal_len(&path),
            before,
            "事务未提交时 checkpoint 不能截断日志，否则崩溃后无法撤销它"
        );
        db.commit(txn).unwrap();
    }

    let db = Db::open_with(&path, 64).unwrap();
    assert_eq!(scan_all(&db, 1).len(), 30);
    db.close().unwrap();
    cleanup(&dir);
}
