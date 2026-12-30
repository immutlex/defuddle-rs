//! The limits of `defuddle-mcp` come from `defuddle-limits.toml` beside it.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};

const SHIPPED: &str = include_str!("../defuddle-limits.toml");

/// The program alone in a folder of its own, with `limits` beside it.
fn alone(limits: Option<&str>) -> (tempfile::TempDir, PathBuf) {
    let built = PathBuf::from(env!("CARGO_BIN_EXE_defuddle-mcp"));
    // Inside the target folder, so that the program can be linked into it.
    let folder = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let program = folder.path().join(built.file_name().unwrap());
    std::fs::hard_link(built, &program).unwrap();
    if let Some(limits) = limits {
        std::fs::write(folder.path().join("defuddle-limits.toml"), limits).unwrap();
    }
    (folder, program)
}

#[test]
fn an_unusable_limits_file_is_refused_by_name_before_anything_starts() {
    let cases = [
        (None, "defuddle-limits.toml"),
        (
            Some(SHIPPED.replace("max_redirects = 5\n", "")),
            "max_redirects",
        ),
        (
            Some(SHIPPED.replace("max_redirects =", "max_redirect =")),
            "max_redirect",
        ),
        (
            Some(SHIPPED.replace("max_redirects = 5", "max_redirects = 0")),
            "max_redirects = 0",
        ),
    ];
    for (limits, named) in cases {
        let (_folder, program) = alone(limits.as_deref());
        // Flags for every number do not excuse the file.
        let output = Command::new(program)
            .args(["stdio", "--max-body-bytes", "1024", "--max-redirects", "5"])
            .args(["--max-message-bytes", "1024"])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let diagnostic = String::from_utf8(output.stderr).unwrap();
        assert!(!output.status.success(), "{named}: {diagnostic}");
        assert!(diagnostic.contains(named), "{named}: {diagnostic}");
    }
}

#[test]
fn the_listening_line_says_each_limit_and_where_it_came_from() {
    let (_folder, program) = alone(Some(SHIPPED));
    let mut child = Command::new(program)
        .args(["http", "--stateless", "--bind", "127.0.0.1:0"])
        .args(["--max-redirects", "2"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let line = BufReader::new(child.stderr.take().unwrap())
        .lines()
        .next()
        .unwrap()
        .unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(
        line.ends_with(
            " max_body_bytes=4194304(file) max_redirects=2(operator) \
             max_message_bytes=8388608(file)"
        ),
        "{line}"
    );
}
