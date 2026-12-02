//! 集成测试：进程级冒烟测试，验证「非交互 stdin → 正常退出 + 落盘」。

use std::io::Write;
use std::process::{Command, Stdio};

#[test]
fn repl_starts_and_exits_cleanly() {
    let dir = std::env::temp_dir().join(format!("minidb_cli_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("cli.db");
    let _ = std::fs::remove_file(&db);

    let mut child = Command::new(env!("CARGO_BIN_EXE_minidb"))
        .arg(&db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("启动 minidb 失败");

    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b".info\nexit\n")
        .unwrap();

    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "进程异常退出: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("MiniDB"), "缺少横幅: {stdout}");
    assert!(stdout.contains("page count"), "缺少 .info 输出: {stdout}");
    assert!(db.exists(), "数据库文件未创建");

    let _ = std::fs::remove_dir_all(&dir);
}
