use std::path::Path;
use std::process::{Command, Output};
use std::{fs, io};

fn check(root: &Path) -> io::Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["check-no-comments", "--root"])
        .arg(root)
        .output()
}

#[test]
fn reports_all_comments_at_one_based_character_positions() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    fs::write(
        dir.path().join("test.rs"),
        concat!(
            "é; // line\r\n",
            "  /// outer\n",
            "//! inner\n",
            "/* plain */ /** outer */\n",
            " /*! inner */\n",
            "   /* nested /* still inside */\n",
            "end */ // after nested\n",
            " /* open /* closed */",
        ),
    )?;
    let output = check(dir.path())?;
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        concat!(
            "test.rs:1:4: line comment\n",
            "test.rs:2:3: outer line doc comment\n",
            "test.rs:3:1: inner line doc comment\n",
            "test.rs:4:1: block comment\n",
            "test.rs:4:13: outer block doc comment\n",
            "test.rs:5:2: inner block doc comment\n",
            "test.rs:6:4: block comment\n",
            "test.rs:7:8: line comment\n",
            "test.rs:8:2: unclosed block comment\n",
        )
    );
    Ok(())
}

#[test]
fn reports_doc_assignments_at_the_attribute_name() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    fs::write(
        dir.path().join("attrs.rs"),
        r#"#![doc = "module prose"]
#[doc = "prose"]
#[ doc = "prose" ]
#[cfg_attr(all(), doc = "prose")]
#[cfg_attr(any(unix, test), cfg_attr(all(),
    doc
    = include_str!("notes.md")), r#doc = "more")]
struct Item;"#,
    )?;
    let output = check(dir.path())?;
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        concat!(
            "attrs.rs:1:4: doc attribute\n",
            "attrs.rs:2:3: doc attribute\n",
            "attrs.rs:3:4: doc attribute\n",
            "attrs.rs:4:19: doc attribute\n",
            "attrs.rs:6:5: doc attribute\n",
            "attrs.rs:7:34: doc attribute\n",
        )
    );
    Ok(())
}

#[test]
fn permits_doc_identifiers_literals_and_non_prose_attributes() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    fs::write(
        dir.path().join("clean.rs"),
        r##"
        #[doc(hidden)]
        #[cfg_attr(any(unix, doc = "flag"), doc(hidden))]
        #[cfg_attr(all(), custom[flag, doc = "option"])]
        struct Item {
            #[serde(rename = "doc")]
            doc: u8,
        }
        const S: &str = "#[doc = \"ok\"]";
        const RAW: &str = r#"#![doc = "ok"]"#;
        fn example() {
            let doc = 1;
            let mut item = Item { doc };
            item.doc = 2;
        }
        "##,
    )?;
    let output = check(dir.path())?;
    assert!(output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
    Ok(())
}

#[test]
fn ignores_delimiters_inside_rust_2024_literals_and_division() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    fs::write(
        dir.path().join("literals.rs"),
        r###"
        let _ = "https://example.com";
        let _ = r#"/* not a comment */ //"#;
        let _ = b"// bytes";
        let _ = br#"/* raw bytes */"#;
        let _ = c"// cstr";
        let _ = cr#"/* raw cstr */ //"#;
        let _ = cr##"embedded "# /* still raw */ //"##;
        let _ = '/';
        let _ = a / b;
        "###,
    )?;
    let output = check(dir.path())?;
    assert!(output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
    Ok(())
}

#[test]
fn scans_mixed_case_extensions_and_skips_only_reserved_root_dirs() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    for file in [
        "crates/a/build.rs",
        "crates/a/src/.git/mod.rs",
        "crates/a/src/local/mod.rs",
        "crates/a/src/sub/lib.rs",
        "crates/a/src/target/mod.rs",
        "tests/mixed.Rs",
        "tests/targeted/test.rs",
        "target/generated.rs",
        "local/private.rs",
        ".git/ignored.rs",
        "readme.md",
    ] {
        let path = dir.path().join(file);
        fs::create_dir_all(
            path.parent()
                .ok_or_else(|| io::Error::other("missing parent"))?,
        )?;
        fs::write(path, "\n // comment")?;
    }
    let output = check(dir.path())?;
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut lines: Vec<_> = stderr.lines().collect();
    lines.sort_unstable();
    assert_eq!(
        lines,
        [
            "crates/a/build.rs:2:2: line comment",
            "crates/a/src/.git/mod.rs:2:2: line comment",
            "crates/a/src/local/mod.rs:2:2: line comment",
            "crates/a/src/sub/lib.rs:2:2: line comment",
            "crates/a/src/target/mod.rs:2:2: line comment",
            "tests/mixed.Rs:2:2: line comment",
            "tests/targeted/test.rs:2:2: line comment",
        ]
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn rejects_symlinks_to_clean_files_and_directories() -> io::Result<()> {
    let outside = tempfile::tempdir()?;
    let source = outside.path().join("clean.rs");
    fs::write(&source, "fn main() {}")?;
    for (target, link) in [
        (outside.path(), "linked_dir"),
        (source.as_path(), "linked.rs"),
    ] {
        let root = tempfile::tempdir()?;
        std::os::unix::fs::symlink(target, root.path().join(link))?;
        let output = check(root.path())?;
        assert_eq!(output.status.code(), Some(1), "{link}");
        assert!(String::from_utf8_lossy(&output.stderr).contains(&format!("{link}: symlink")));
    }
    Ok(())
}

#[test]
fn unreadable_source_never_passes_as_clean() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    fs::write(dir.path().join("invalid.rs"), [0xff])?;
    let output = check(dir.path())?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("invalid.rs"));
    Ok(())
}
