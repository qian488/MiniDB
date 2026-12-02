-- 01: 建表 / 插入 / 查询 / 更新 / 删除 的基本闭环。
-- 期望文件由 `MINIDB_BLESS=1 cargo test --test sql_scripts` 生成后人工核对。
CREATE TABLE users (id INT PRIMARY KEY, name TEXT NOT NULL, score REAL);
INSERT INTO users VALUES (1,'alice',9.5), (2,'bob',7.25), (3,'carol',8.0);
SELECT id, name, score FROM users ORDER BY id;
SELECT count(*) FROM users WHERE score > 8;
UPDATE users SET score = 10.0 WHERE id = 2;
SELECT name, score FROM users ORDER BY score DESC, name;
DELETE FROM users WHERE id = 1;
SELECT id, name FROM users ORDER BY id;
