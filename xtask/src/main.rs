use ra_ap_rustc_lexer::{DocStyle, FrontmatterAllowed, TokenKind, tokenize};
use std::path::Path;
use std::process::ExitCode;
use std::{env, fs, io};

fn main() -> io::Result<ExitCode> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let root = match args.as_slice() {
        [cmd] if cmd == "check-no-comments" => Path::new(env!("CARGO_MANIFEST_DIR")).join(".."),
        [cmd, flag, path] if cmd == "check-no-comments" && flag == "--root" => path.into(),
        _ => {
            eprintln!("usage: cargo xtask check-no-comments [--root <path>]");
            return Ok(ExitCode::FAILURE);
        }
    };
    Ok(if scan(&root, Path::new(""))? {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn scan(root: &Path, directory: &Path) -> io::Result<bool> {
    let mut found = false;
    for entry in fs::read_dir(root.join(directory))? {
        let entry = entry?;
        let name = entry.file_name();
        let relative = directory.join(&name);
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            return Err(io::Error::other(format!(
                "{}: symlink not allowed",
                relative.display()
            )));
        }
        if kind.is_dir() {
            if directory.as_os_str().is_empty()
                && (name == ".git" || name == "target" || name == "local")
            {
                continue;
            }
            found |= scan(root, &relative)?;
        } else if relative
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("rs"))
        {
            if !kind.is_file() {
                return Err(io::Error::other(format!(
                    "{}: expected regular file",
                    relative.display()
                )));
            }
            let source = fs::read_to_string(entry.path()).map_err(|err| {
                io::Error::new(err.kind(), format!("{}: {err}", relative.display()))
            })?;
            found |= check_source(&relative, &source)?;
        }
    }
    Ok(found)
}

enum Attribute {
    Other,
    Pound,
    Name,
    CfgAttr,
    Doc(usize, usize),
}

fn check_source(path: &Path, source: &str) -> io::Result<bool> {
    let mut found = false;
    let mut remaining = source;
    let (mut line, mut column) = (1_usize, 1_usize);
    let mut attribute = Attribute::Other;
    let mut cfg_attr_groups = Vec::new();
    for token in tokenize(source, FrontmatterAllowed::No) {
        let (text, rest) = remaining
            .split_at_checked(token.len as usize)
            .ok_or_else(|| io::Error::other("invalid token boundary"))?;
        remaining = rest;
        if let Some(kind) = comment_kind(token.kind) {
            eprintln!("{}:{line}:{column}: {kind}", path.display());
            found = true;
        } else if token.kind != TokenKind::Whitespace {
            match token.kind {
                TokenKind::OpenParen | TokenKind::OpenBracket | TokenKind::OpenBrace => {
                    cfg_attr_groups.push(matches!(attribute, Attribute::CfgAttr));
                }
                TokenKind::CloseParen | TokenKind::CloseBracket | TokenKind::CloseBrace => {
                    cfg_attr_groups.pop();
                }
                _ => {}
            }
            attribute = match (attribute, text) {
                (_, "#") | (Attribute::Pound, "!") => Attribute::Pound,
                (Attribute::Pound, "[") => Attribute::Name,
                (Attribute::Name, "doc" | "r#doc") => Attribute::Doc(line, column),
                (Attribute::Name, "cfg_attr" | "r#cfg_attr") => Attribute::CfgAttr,
                (_, ",") if cfg_attr_groups.last() == Some(&true) => Attribute::Name,
                (Attribute::Doc(row, col), "=") => {
                    eprintln!("{}:{row}:{col}: doc attribute", path.display());
                    found = true;
                    Attribute::Other
                }
                _ => Attribute::Other,
            };
        }
        for character in text.chars() {
            if character == '\n' {
                line += 1;
                column = 1;
            } else {
                column += 1;
            }
        }
    }
    Ok(found)
}

fn comment_kind(kind: TokenKind) -> Option<&'static str> {
    match kind {
        TokenKind::LineComment { doc_style } => Some(match doc_style {
            None => "line comment",
            Some(DocStyle::Outer) => "outer line doc comment",
            Some(DocStyle::Inner) => "inner line doc comment",
        }),
        TokenKind::BlockComment {
            terminated: false, ..
        } => Some("unclosed block comment"),
        TokenKind::BlockComment { doc_style, .. } => Some(match doc_style {
            None => "block comment",
            Some(DocStyle::Outer) => "outer block doc comment",
            Some(DocStyle::Inner) => "inner block doc comment",
        }),
        _ => None,
    }
}
