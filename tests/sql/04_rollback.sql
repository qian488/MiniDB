-- 04: 事务回滚必须真的撤销（M6 的门槛）。
-- 这里刻意把「事务内看到的样子」和「回滚后看到的样子」都打出来：
-- 只断言最终态的话，一个「什么都不做」的 ROLLBACK 也能过。
CREATE TABLE acct (id INT PRIMARY KEY, owner TEXT, balance INT);
INSERT INTO acct VALUES (1,'alice',100), (2,'bob',50);

BEGIN;
INSERT INTO acct VALUES (3,'carol',0);
SELECT count(*) FROM acct;
ROLLBACK;
SELECT count(*) FROM acct;

BEGIN;
UPDATE acct SET balance = balance - 80 WHERE id = 1;
SELECT id, balance FROM acct ORDER BY id;
ROLLBACK;
SELECT id, balance FROM acct ORDER BY id;

BEGIN;
DELETE FROM acct WHERE id = 2;
SELECT count(*) FROM acct;
ROLLBACK;
SELECT owner FROM acct WHERE id = 2;

-- 语句失败 = 整事务回滚（Postgres 语义）
BEGIN;
INSERT INTO acct VALUES (4,'dave',1);
INSERT INTO acct VALUES (1,'dup',2);
SELECT count(*) FROM acct;
COMMIT;

-- DDL 不能在显式事务里执行；拒绝发生在语句开始前，事务本身不受影响
BEGIN;
CREATE TABLE nope (id INT);
SELECT count(*) FROM acct;
COMMIT;
