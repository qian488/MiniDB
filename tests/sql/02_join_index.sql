-- 02: JOIN + 索引点查 + ORDER BY/LIMIT/OFFSET + EXPLAIN。
CREATE TABLE dept (id INT PRIMARY KEY, dname TEXT);
CREATE TABLE emp (id INT PRIMARY KEY, name TEXT, did INT, salary REAL, active BOOL);
INSERT INTO dept VALUES (1,'rd'), (2,'sales');
INSERT INTO emp VALUES (1,'alice',1,100.5,TRUE), (2,'bob',1,90.0,FALSE), (3,'carol',2,80.25,TRUE), (4,'dave',NULL,70.0,TRUE);
SELECT e.name, d.dname, e.salary FROM emp e JOIN dept d ON e.did = d.id WHERE e.active = TRUE ORDER BY e.salary DESC;
SELECT name FROM emp WHERE did IS NULL;
SELECT name FROM emp ORDER BY salary DESC LIMIT 2 OFFSET 1;
EXPLAIN SELECT name FROM emp WHERE id = 3;
EXPLAIN SELECT e.name FROM emp e JOIN dept d ON e.did = d.id WHERE e.did = 1 AND e.active = TRUE;
