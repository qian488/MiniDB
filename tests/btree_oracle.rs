//! B+Tree 验收（M4）：与 `BTreeMap` 对拍 + 崩溃后结构自洽。
//!
//! 对拍的价值在于「用一份显然正确的实现当预言机」：随机插入/删除/查询，每一步都比
//! 对结果，比手写断言更容易抓到分裂、借位、边界上的错。索引里最容易静默出错的
//! 三个地方——重复键跨分裂点、删除后路由、范围扫描边界——都在这里被反复揉搓。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use minidb::btree::{BTree, KeyBuilder};
use minidb::common::rid::Rid;
use minidb::database::Database;
use minidb::db::Db;
use minidb::record::format::Value;
use minidb::wal::log::{Wal, WAL_HEADER_SIZE};
use minidb::wal::record::Payload;

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("minidb_m4_{tag}_{}_{}", std::process::id(), nanos));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn cleanup(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
}

fn ikey(v: i64) -> Vec<u8> {
    KeyBuilder::new().push_int(v).finish()
}

/// 确定性 LCG：测试必须可复现，不能用系统随机数。
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed.wrapping_mul(6364136223846793005).wrapping_add(1))
    }
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 17
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn dump(tree: &BTree, db: &Db) -> Vec<(Vec<u8>, Rid)> {
    let mut out = Vec::new();
    let n = tree
        .scan(db.pool(), None, None, |k, rid| {
            out.push((k.to_vec(), rid));
            Ok(())
        })
        .unwrap();
    assert_eq!(n, out.len());
    out
}

type Oracle = BTreeMap<Vec<u8>, BTreeSet<Rid>>;

fn oracle_dump(o: &Oracle) -> Vec<(Vec<u8>, Rid)> {
    let mut out = Vec::new();
    for (k, rids) in o {
        for r in rids {
            out.push((k.clone(), *r));
        }
    }
    out
}

#[test]
fn random_operations_match_btreemap() {
    let dir = temp_dir("oracle");
    let path = dir.join("t.db");
    let db = Db::open_with(&path, 64).unwrap();
    let tree = BTree::create(db.pool(), 1).unwrap();
    let mut oracle: Oracle = BTreeMap::new();
    let mut rng = Rng::new(20261201);

    // 键空间故意开得很小（300）：制造大量重复键，逼出「同一 key 跨叶子」的路径
    for step in 0..15_000u64 {
        let key = ikey(rng.below(300) as i64);
        let rid = Rid {
            page_id: 1 + rng.below(7) as u32,
            slot_id: rng.below(13) as u16,
        };
        if rng.below(100) < 65 {
            let inserted = tree.insert(db.pool(), &key, rid).unwrap();
            let expect = oracle.entry(key.clone()).or_default().insert(rid);
            assert_eq!(inserted, expect, "step {step}: insert 返回值不符");
        } else {
            let deleted = tree.delete(db.pool(), &key, rid).unwrap();
            let expect = match oracle.get_mut(&key) {
                Some(set) => set.remove(&rid),
                None => false,
            };
            if oracle.get(&key).map(|s| s.is_empty()).unwrap_or(false) {
                oracle.remove(&key);
            }
            assert_eq!(deleted, expect, "step {step}: delete 返回值不符");
        }

        if step % 500 == 499 {
            let got = dump(&tree, &db);
            assert_eq!(got, oracle_dump(&oracle), "step {step}: 全量扫描不一致");
            tree.validate(db.pool()).unwrap();
        }
    }

    // 点查逐个键核对（数量多，放在最后做一次）
    for (k, rids) in &oracle {
        let got: Vec<Rid> = tree.get(db.pool(), k).unwrap();
        let want: Vec<Rid> = rids.iter().copied().collect();
        assert_eq!(got, want, "键 {:?} 的点查结果不一致", k);
    }
    let stats = tree.validate(db.pool()).unwrap();
    assert_eq!(stats.entries as usize, oracle_dump(&oracle).len());
    drop(db);
    cleanup(&dir);
}

#[test]
fn sequential_inserts_grow_the_tree_and_stay_sorted() {
    let dir = temp_dir("seq");
    let path = dir.join("t.db");
    let db = Db::open_with(&path, 128).unwrap();
    let tree = BTree::create(db.pool(), 1).unwrap();

    for i in 0..20_000i64 {
        let rid = Rid {
            page_id: (i as u32 % 97) + 1,
            slot_id: (i % 41) as u16,
        };
        assert!(tree.insert(db.pool(), &ikey(i), rid).unwrap());
    }

    let stats = tree.validate(db.pool()).unwrap();
    assert_eq!(stats.entries, 20_000);
    assert!(stats.height >= 3, "2 万条至少三层，实际 {}", stats.height);
    assert!(stats.leaves > 20, "叶子数 {}", stats.leaves);

    // 抽查：负数区间、边界、越界
    for probe in [-1i64, 0, 1, 9_999, 19_999, 20_000] {
        let got = tree.get(db.pool(), &ikey(probe)).unwrap();
        if (0..20_000).contains(&probe) {
            assert_eq!(got.len(), 1, "key {probe} 应命中一条");
            assert_eq!(got[0].page_id, (probe as u32 % 97) + 1);
        } else {
            assert!(got.is_empty(), "key {probe} 不该存在");
        }
    }

    // 范围扫描边界：闭区间
    let mut seen = Vec::new();
    let n = tree
        .scan(db.pool(), Some(&ikey(100)), Some(&ikey(199)), |k, _| {
            seen.push(k.to_vec());
            Ok(())
        })
        .unwrap();
    assert_eq!(n, 100);
    assert_eq!(seen.first().unwrap(), &ikey(100));
    assert_eq!(seen.last().unwrap(), &ikey(199));

    drop(db);
    cleanup(&dir);
}

#[test]
fn duplicate_keys_span_multiple_leaves() {
    let dir = temp_dir("dups");
    let path = dir.join("t.db");
    let db = Db::open_with(&path, 32).unwrap();
    let tree = BTree::create(db.pool(), 1).unwrap();

    let key = ikey(7);
    let total = 3_000u32;
    for i in 0..total {
        let rid = Rid {
            page_id: i / 50 + 1,
            slot_id: (i % 50) as u16,
        };
        assert!(tree.insert(db.pool(), &key, rid).unwrap());
    }
    let got = tree.get(db.pool(), &key).unwrap();
    assert_eq!(got.len() as u32, total, "同一 key 的条目必须全部可查");
    assert!(got.windows(2).all(|w| w[0] < w[1]), "点查结果须按 RID 升序");

    let stats = tree.validate(db.pool()).unwrap();
    assert_eq!(stats.entries as u32, total);
    assert!(stats.leaves >= 2, "3000 条同名条目应跨多页");

    // 逐个删除，必须每条都删得掉
    for i in 0..total {
        let rid = Rid {
            page_id: i / 50 + 1,
            slot_id: (i % 50) as u16,
        };
        assert!(
            tree.delete(db.pool(), &key, rid).unwrap(),
            "第 {i} 条删不掉"
        );
    }
    assert!(tree.get(db.pool(), &key).unwrap().is_empty());
    let stats = tree.validate(db.pool()).unwrap();
    assert_eq!(stats.entries, 0);
    assert_eq!(stats.height, 1, "全删完应塌回单层");

    drop(db);
    cleanup(&dir);
}

#[test]
fn delete_everything_collapses_to_empty_tree() {
    let dir = temp_dir("drain");
    let path = dir.join("t.db");
    let db = Db::open_with(&path, 64).unwrap();
    let tree = BTree::create(db.pool(), 1).unwrap();

    let n = 6_000i64;
    for i in 0..n {
        tree.insert(
            db.pool(),
            &ikey(i),
            Rid {
                page_id: 1,
                slot_id: 1,
            },
        )
        .unwrap();
    }
    tree.validate(db.pool()).unwrap();
    for i in 0..n {
        assert!(tree
            .delete(
                db.pool(),
                &ikey(i),
                Rid {
                    page_id: 1,
                    slot_id: 1
                }
            )
            .unwrap());
    }
    let stats = tree.validate(db.pool()).unwrap();
    assert_eq!(stats.entries, 0);
    assert_eq!(stats.height, 1);
    assert_eq!(dump(&tree, &db).len(), 0);

    // 空树还能继续用
    assert!(tree
        .insert(
            db.pool(),
            &ikey(42),
            Rid {
                page_id: 1,
                slot_id: 1
            }
        )
        .unwrap());
    assert_eq!(tree.get(db.pool(), &ikey(42)).unwrap().len(), 1);

    drop(db);
    cleanup(&dir);
}

#[test]
fn range_scan_matches_oracle_with_gaps() {
    let dir = temp_dir("range");
    let path = dir.join("t.db");
    let db = Db::open_with(&path, 16).unwrap();
    let tree = BTree::create(db.pool(), 1).unwrap();
    let mut oracle: Oracle = BTreeMap::new();
    let mut rng = Rng::new(7);

    for i in 0..4_000i64 {
        let key = ikey(i * 2 - 3_000); // 稀疏且含负数
        let rid = Rid {
            page_id: 1 + (i as u32 % 3),
            slot_id: (i % 7) as u16,
        };
        tree.insert(db.pool(), &key, rid).unwrap();
        oracle.entry(key).or_default().insert(rid);
    }

    for _ in 0..40 {
        let a = rng.below(12_000) as i64 - 5_000;
        let b = a + rng.below(3_000) as i64;
        let lo = ikey(a);
        let hi = ikey(b);
        let mut got = Vec::new();
        tree.scan(db.pool(), Some(&lo), Some(&hi), |k, rid| {
            got.push((k.to_vec(), rid));
            Ok(())
        })
        .unwrap();
        let want: Vec<(Vec<u8>, Rid)> = oracle
            .range(lo.clone()..=hi.clone())
            .flat_map(|(k, rids)| rids.iter().map(move |r| (k.clone(), *r)))
            .collect();
        assert_eq!(got.len(), want.len(), "范围 [{a}, {b}] 条数不符");
        got.sort();
        let mut want_sorted = want;
        want_sorted.sort();
        assert_eq!(got, want_sorted, "范围 [{a}, {b}] 内容不符");
    }

    drop(db);
    cleanup(&dir);
}

#[test]
fn tiny_buffer_pool_forces_eviction_path() {
    let dir = temp_dir("frames");
    let path = dir.join("t.db");
    let db = Db::open_with(&path, 8).unwrap();
    let tree = BTree::create(db.pool(), 1).unwrap();

    let mut rng = Rng::new(99);
    for i in 0..5_000i64 {
        let rid = Rid {
            page_id: 1,
            slot_id: (i % 64) as u16,
        };
        tree.insert(db.pool(), &ikey(rng.below(5_000) as i64), rid)
            .unwrap();
    }
    let stats = db.pool().stats();
    assert!(stats.evictions > 0, "8 帧装整棵树必然发生淘汰: {stats:?}");
    tree.validate(db.pool()).unwrap();
    assert_eq!(db.pool().pinned_frames(), 0, "所有 guard 都应释放");
    drop(db);
    cleanup(&dir);
}

#[test]
fn tree_survives_reopen() {
    let dir = temp_dir("reopen");
    let path = dir.join("t.db");
    let anchor;
    {
        let db = Db::open_with(&path, 64).unwrap();
        let tree = BTree::create(db.pool(), 1).unwrap();
        anchor = tree.anchor_page();
        for i in 0..5_000i64 {
            tree.insert(
                db.pool(),
                &ikey(i),
                Rid {
                    page_id: 1,
                    slot_id: (i % 9) as u16,
                },
            )
            .unwrap();
        }
        db.checkpoint().unwrap();
    }

    let db = Db::open_with(&path, 64).unwrap();
    let tree = BTree::open(db.pool(), 1, anchor).unwrap();
    let stats = tree.validate(db.pool()).unwrap();
    assert_eq!(stats.entries, 5_000);
    for i in (0..5_000i64).step_by(37) {
        assert_eq!(tree.get(db.pool(), &ikey(i)).unwrap().len(), 1, "key {i}");
    }
    drop(db);
    cleanup(&dir);
}

#[test]
fn committed_index_survives_crash() {
    let dir = temp_dir("crash_commit");
    let path = dir.join("t.db");
    let anchor;
    let committed = 2_000i64;
    {
        let db = Db::open_with(&path, 32).unwrap();
        let boot = db.begin().unwrap();
        let tree = BTree::create(db.pool(), 1).unwrap();
        anchor = tree.anchor_page();
        db.commit(boot).unwrap();

        let txn = db.begin().unwrap();
        for i in 0..committed {
            tree.insert(
                db.pool(),
                &ikey(i),
                Rid {
                    page_id: 1,
                    slot_id: (i % 5) as u16,
                },
            )
            .unwrap();
        }
        db.commit(txn).unwrap();
        db.pool().abandon();
    }

    let db = Db::open_with(&path, 32).unwrap();
    let tree = BTree::open(db.pool(), 1, anchor).unwrap();
    let stats = tree.validate(db.pool()).unwrap();
    assert_eq!(stats.entries, committed as u64, "已提交的索引条目不能丢");
    for i in (0..committed).step_by(53) {
        assert_eq!(tree.get(db.pool(), &ikey(i)).unwrap().len(), 1, "key {i}");
    }
    drop(db);
    cleanup(&dir);
}

#[test]
fn crash_mid_transaction_leaves_a_valid_tree() {
    let dir = temp_dir("crash_mid");
    let path = dir.join("t.db");
    let anchor;
    let committed = 1_000i64;
    {
        let db = Db::open_with(&path, 16).unwrap();
        let boot = db.begin().unwrap();
        let tree = BTree::create(db.pool(), 1).unwrap();
        anchor = tree.anchor_page();
        db.commit(boot).unwrap();

        let txn = db.begin().unwrap();
        for i in 0..committed {
            tree.insert(
                db.pool(),
                &ikey(i),
                Rid {
                    page_id: 1,
                    slot_id: 0,
                },
            )
            .unwrap();
        }
        db.commit(txn).unwrap();

        // 开一个新事务，写一半就「断电」：没有 COMMIT，因此这些页不保证落盘
        let _txn = db.begin().unwrap();
        for i in committed..(committed + 800) {
            tree.insert(
                db.pool(),
                &ikey(i),
                Rid {
                    page_id: 1,
                    slot_id: 1,
                },
            )
            .unwrap();
        }
        db.pool().abandon();
    }

    let db = Db::open_with(&path, 16).unwrap();
    let tree = BTree::open(db.pool(), 1, anchor).unwrap();
    // 结构必须自洽（没有 undo，所以不保证半成品被撤销，但绝不能坏）
    let stats = tree.validate(db.pool()).unwrap();
    assert!(stats.entries >= committed as u64, "已提交条目不能少");
    for i in (0..committed).step_by(41) {
        assert_eq!(tree.get(db.pool(), &ikey(i)).unwrap().len(), 1, "key {i}");
    }
    // 崩溃后仍可继续写
    assert!(tree
        .insert(
            db.pool(),
            &ikey(999_999),
            Rid {
                page_id: 2,
                slot_id: 2
            }
        )
        .unwrap());
    tree.validate(db.pool()).unwrap();
    drop(db);
    cleanup(&dir);
}

#[test]
fn random_keys_with_text_columns_match_oracle() {
    let dir = temp_dir("text");
    let path = dir.join("t.db");
    let db = Db::open_with(&path, 24).unwrap();
    let tree = BTree::create(db.pool(), 1).unwrap();
    let mut oracle: Oracle = BTreeMap::new();
    let mut rng = Rng::new(4242);

    let alphabet = ["a", "b", "c", "中", "文", "\u{0}", ""];
    for _ in 0..3_000 {
        let a = alphabet[rng.below(alphabet.len() as u64) as usize];
        let b = alphabet[rng.below(alphabet.len() as u64) as usize];
        let key = KeyBuilder::new()
            .push_text(a)
            .push_int(rng.below(5) as i64)
            .push_text(b)
            .finish();
        let rid = Rid {
            page_id: 1 + rng.below(4) as u32,
            slot_id: rng.below(9) as u16,
        };
        let inserted = tree.insert(db.pool(), &key, rid).unwrap();
        let expect = oracle.entry(key).or_default().insert(rid);
        assert_eq!(inserted, expect);
    }
    let got = dump(&tree, &db);
    assert_eq!(got, oracle_dump(&oracle));
    tree.validate(db.pool()).unwrap();
    drop(db);
    cleanup(&dir);
}

/// 在随机的崩溃点反复重启：每次都应该得到一个**结构合法**的树，且已提交的条目不丢。
///
/// 这里专门覆盖分裂的中间状态（`split_copy` 与 `trim` 之间中断），那是索引最脆弱的窗口。
#[test]
fn random_crash_points_never_break_the_tree() {
    let dir = temp_dir("crash_loop");
    let mut failures = Vec::new();

    for seed in 0..20u64 {
        let path = dir.join(format!("t{seed}.db"));
        let mut rng = Rng::new(seed + 7);
        let committed = 300 + rng.below(400);
        let pending = rng.below(300);
        let anchor;

        {
            let db = Db::open_with(&path, 8).unwrap();
            let boot = db.begin().unwrap();
            let tree = BTree::create(db.pool(), 1).unwrap();
            anchor = tree.anchor_page();
            db.commit(boot).unwrap();

            let txn = db.begin().unwrap();
            for i in 0..committed {
                let k = ikey(rng.below(2_000) as i64);
                tree.insert(
                    db.pool(),
                    &k,
                    Rid {
                        page_id: 1 + (i % 5) as u32,
                        slot_id: (i % 16) as u16,
                    },
                )
                .unwrap();
            }
            db.commit(txn).unwrap();

            // 未提交的写入：崩溃后它们可能部分存在，但不能破坏结构
            let _t = db.begin().unwrap();
            for i in 0..pending {
                let k = ikey(rng.below(2_000) as i64);
                tree.insert(
                    db.pool(),
                    &k,
                    Rid {
                        page_id: 9,
                        slot_id: (i % 8) as u16,
                    },
                )
                .unwrap();
            }
            db.pool().abandon();
        }

        let db = Db::open_with(&path, 8).unwrap();
        let tree = BTree::open(db.pool(), 1, anchor).unwrap();
        if let Err(err) = tree.validate(db.pool()) {
            failures.push(format!("seed {seed}: 结构校验失败: {err}"));
            continue;
        }
        // 崩溃后仍要可读可写
        let stats = tree.validate(db.pool()).unwrap();
        if stats.entries + 1 < committed {
            failures.push(format!(
                "seed {seed}: 条目数 {} 少于已提交的 {committed}",
                stats.entries
            ));
        }
        let probe = ikey(123_456);
        tree.insert(
            db.pool(),
            &probe,
            Rid {
                page_id: 2,
                slot_id: 3,
            },
        )
        .unwrap();
        if let Err(err) = tree.validate(db.pool()) {
            failures.push(format!("seed {seed}: 崩溃后继续写入再校验失败: {err}"));
        }
        drop(db);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("db.wal"));
    }

    assert!(
        failures.is_empty(),
        "崩溃恢复问题:\n{}",
        failures.join("\n")
    );
    cleanup(&dir);
}

#[test]
fn rollback_preserves_committed_entries_moved_during_splits() {
    let dir = temp_dir("split_rollback");
    let path = dir.join("t.db");
    for crash in [false, true] {
        let path = path.with_extension(if crash { "crash.db" } else { "rollback.db" });
        let mut db = Database::open_with(&path, 32, false).unwrap();
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, v INT)")
            .unwrap();
        db.execute("BEGIN").unwrap();
        for i in 0..150 {
            db.execute_one(&format!("INSERT INTO t VALUES ({}, {})", i * 2, i))
                .unwrap();
        }
        db.execute("COMMIT").unwrap();
        db.execute("BEGIN").unwrap();
        for i in 0..150 {
            db.execute_one(&format!("INSERT INTO t VALUES ({}, {})", i * 2 + 1, -i))
                .unwrap();
        }
        if crash {
            db.db()
                .pool()
                .wal()
                .unwrap()
                .borrow_mut()
                .flush_all()
                .unwrap();
            db.db().pool().abandon();
            drop(db);
            db = Database::open_with(&path, 32, false).unwrap();
        } else {
            db.execute("ROLLBACK").unwrap();
        }
        for i in 0..150 {
            let rs = db
                .execute_one(&format!("SELECT v FROM t WHERE id = {}", i * 2))
                .unwrap();
            assert_eq!(
                rs.rows,
                vec![vec![Value::Int(i)]],
                "crash={crash}, id={}",
                i * 2
            );
        }
        let rs = db
            .execute_one("SELECT id FROM t WHERE id >= 0 ORDER BY id")
            .unwrap();
        assert_eq!(
            rs.rows,
            (0..150)
                .map(|i| vec![Value::Int(i * 2)])
                .collect::<Vec<_>>()
        );
        drop(db);
    }
    cleanup(&dir);
}

#[test]
fn draining_middle_leaves_preserves_range_order_and_reuses_pages() {
    let dir = temp_dir("prune");
    let db = Db::open_with(dir.join("t.db"), 16).unwrap();
    let tree = BTree::create(db.pool(), 1).unwrap();
    let rid = Rid {
        page_id: 1,
        slot_id: 1,
    };
    let n = 2_000;
    for i in 0..n {
        tree.insert(db.pool(), &ikey(i), rid).unwrap();
    }
    for i in 400..1600 {
        assert!(tree.delete(db.pool(), &ikey(i), rid).unwrap());
    }
    assert!(tree.validate(db.pool()).is_ok());
    assert_eq!(
        dump(&tree, &db),
        (0..400)
            .chain(1600..n)
            .map(|i| (ikey(i), rid))
            .collect::<Vec<_>>()
    );
    let page_count = db.pool().page_count();
    for i in 400..1600 {
        tree.insert(db.pool(), &ikey(i), rid).unwrap();
    }
    assert_eq!(tree.validate(db.pool()).unwrap().entries, n as u64);
    assert!(db.pool().page_count() <= page_count + 2);
    drop(db);
    cleanup(&dir);
}

#[test]
fn torn_split_record_leaves_the_pre_split_tree_intact() {
    let dir = temp_dir("split_torn");
    let path = dir.join("t.db");
    let anchor;
    let prior = 162;
    let rid = Rid {
        page_id: 1,
        slot_id: 1,
    };
    let truncate_at;
    let wal_path;
    {
        let db = Db::open_with(&path, 64).unwrap();
        let tree = BTree::create(db.pool(), 1).unwrap();
        anchor = tree.anchor_page();
        for i in 0..prior {
            tree.insert(db.pool(), &ikey(i), rid).unwrap();
        }
        assert_eq!(tree.height(db.pool()).unwrap(), 1);
        db.checkpoint().unwrap();
        let baseline = db.pool().stats().writes;
        tree.insert(db.pool(), &ikey(prior), rid).unwrap();
        assert_eq!(tree.height(db.pool()).unwrap(), 2);
        assert_eq!(db.pool().stats().writes, baseline);
        let wal = db.pool().wal().unwrap();
        let mut wal = wal.borrow_mut();
        wal.flush_all().unwrap();
        let base = wal.base_lsn();
        wal_path = db.wal_path().to_path_buf();
        let mut lsn = base + WAL_HEADER_SIZE;
        loop {
            let rec = Wal::read_record_at(&wal_path, base, lsn).unwrap();
            if matches!(rec.payload, Payload::BtreeStructure { .. }) {
                truncate_at = (lsn - base) as u64 + rec.encoded_len() as u64 - 1;
                break;
            }
            lsn += rec.encoded_len() as u32;
            assert!(lsn < wal.next_lsn());
        }
        drop(wal);
        db.pool().abandon();
    }
    std::fs::OpenOptions::new()
        .write(true)
        .open(&wal_path)
        .unwrap()
        .set_len(truncate_at)
        .unwrap();
    let db = Db::open_with(&path, 64).unwrap();
    let tree = BTree::open(db.pool(), 1, anchor).unwrap();
    assert_eq!(tree.validate(db.pool()).unwrap().height, 1);
    assert_eq!(
        dump(&tree, &db),
        (0..prior).map(|i| (ikey(i), rid)).collect::<Vec<_>>()
    );
    assert!(tree.insert(db.pool(), &ikey(prior), rid).unwrap());
    assert_eq!(tree.validate(db.pool()).unwrap().entries, prior as u64 + 1);
    drop(db);
    cleanup(&dir);
}

#[test]
fn split_reserves_space_for_maximum_size_key_with_mixed_entry_lengths() {
    let dir = temp_dir("mixed_key_lengths");
    let db = Db::open_with(dir.join("t.db"), 16).unwrap();
    let tree = BTree::create(db.pool(), 1).unwrap();
    let rid = Rid {
        page_id: 1,
        slot_id: 1,
    };
    let mut keys = Vec::new();
    for byte in 0..49u8 {
        keys.push(vec![0, byte]);
    }
    for byte in 0..30u8 {
        let mut key = vec![0; minidb::btree::node::MAX_KEY_SIZE];
        key[0] = 1;
        key[1] = byte;
        keys.push(key);
    }
    for key in &keys {
        assert!(tree.insert(db.pool(), key, rid).unwrap());
    }
    assert_eq!(tree.validate(db.pool()).unwrap().entries, keys.len() as u64);
    assert_eq!(
        dump(&tree, &db),
        keys.into_iter().map(|key| (key, rid)).collect::<Vec<_>>()
    );
    drop(db);
    cleanup(&dir);
}
