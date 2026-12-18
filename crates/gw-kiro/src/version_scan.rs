//! 全工作区旧版本身份扫描测试；历史注释与 CHANGELOG 不属于对外自报串。

use std::io::BufRead;
use std::path::{Path, PathBuf};

#[test]
fn 生产字符串不得残留旧版本身份() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .unwrap()
        .to_path_buf();
    let mut failures = Vec::new();
    for relative in ["crates", "admin-ui/src"] {
        scan_directory(&root.join(relative), &mut failures);
    }
    assert!(
        failures.is_empty(),
        "发现旧版本对外自报：\n{}",
        failures.join("\n")
    );
}

fn scan_directory(directory: &Path, failures: &mut Vec<String>) {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) => {
            failures.push(format!("{}: 读取目录失败: {error}", directory.display()));
            return;
        }
    };
    for entry in entries {
        let path = match entry {
            Ok(entry) => entry.path(),
            Err(error) => {
                failures.push(format!("{}: 读取目录项失败: {error}", directory.display()));
                continue;
            }
        };
        if path.is_dir() {
            scan_directory(&path, failures);
        } else if matches!(
            path.extension().and_then(|v| v.to_str()),
            Some("rs" | "ts" | "tsx")
        ) {
            scan_file(&path, failures);
        }
    }
}

fn scan_file(path: &Path, failures: &mut Vec<String>) {
    if path.file_name().and_then(|v| v.to_str()) == Some("version_scan.rs") {
        return;
    }
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) => {
            failures.push(format!("{}: 打开失败: {error}", path.display()));
            return;
        }
    };
    for (index, line) in std::io::BufReader::new(file).lines().enumerate() {
        let line = match line {
            Ok(line) => line,
            Err(error) => {
                failures.push(format!(
                    "{}:{}: 读取失败: {error}",
                    path.display(),
                    index + 1
                ));
                continue;
            }
        };
        let trimmed = line.trim_start();
        if trimmed.starts_with("//") || trimmed.starts_with('*') || trimmed.starts_with("/*") {
            continue;
        }
        for old in ["1.4.121", "0.66.89", "24.22.1"] {
            if line.contains(old) {
                failures.push(format!("{}:{}: 残留 {old}", path.display(), index + 1));
            }
        }
    }
}
