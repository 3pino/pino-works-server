//! 共有フォルダの名前の規則（パスの安全さ、Windows で使えない名前）。
//!
//! 書き込みの前に、パスの区切りごとに [`valid_name`] を通す。`..` や `.`、区切りの文字、
//! Windows で使えない文字や予約名（CON・NUL など）は拒否する。

/// 書き込みの途中のファイルの名前の先頭。一覧には出さず、名前としても使わせない。
pub const TMP_PREFIX: &str = ".disnans-tmp-";

/// Windows の予約名（拡張子を付けても予約）。
const RESERVED: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Windows で使えない文字（`/` `\` を含む）。
const FORBIDDEN_CHARS: &str = "<>:\"/\\|?*";
const MAX_NAME_BYTES: usize = 255;

/// 作成・改名に使えるひとつの名前か。
pub fn valid_name(name: &str) -> bool {
    if name.is_empty() || name.len() > MAX_NAME_BYTES || name == "." || name == ".." {
        return false;
    }
    // 内部用の名前（書き込みの途中のファイルなど）は使わせない
    if is_internal(name) {
        return false;
    }
    // 末尾の . と空白、先頭・末尾の空白は Windows で扱えない
    if name.ends_with('.') || name.ends_with(' ') || name.starts_with(' ') {
        return false;
    }
    if name
        .chars()
        .any(|c| c.is_control() || FORBIDDEN_CHARS.contains(c))
    {
        return false;
    }
    // 拡張子の前の部分が予約名なら、拡張子があっても予約
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    !RESERVED.contains(&stem.as_str())
}

/// ルート直下に作れない予約名（大文字小文字を区別しない）。`attachments` は添付の仮想フォルダ、`.trash` はゴミ箱。
pub const RESERVED_ROOT: &[&str] = &["attachments", ".trash"];

/// ルート直下の予約名か。
pub fn reserved_root(name: &str) -> bool {
    RESERVED_ROOT.iter().any(|r| r.eq_ignore_ascii_case(name))
}

pub const ROOT_FILE_REASON: &str =
    "ルート直下にはフォルダのみ作成できます。ファイルは添付として送信してください";
pub const RESERVED_REASON: &str =
    "attachments と .trash は、ルート直下のフォルダの名前に使用できません";

/// ルート直下で、新しく作ろうとするものを断る理由（作ってよければ None）。
/// - ルート直下に新しいファイルは作れない（既存のファイルの上書き・移動・削除は別に許す）。
///   `files_allowed`（Pinohub Share の `public/`）のときは作れる
/// - 予約名（`attachments`・`.trash`）は、フォルダでも作れない
pub fn root_creation_refusal(
    segs: &[String],
    is_dir: bool,
    exists: bool,
    files_allowed: bool,
) -> Option<&'static str> {
    if segs.len() != 1 {
        return None;
    }
    if reserved_root(&segs[0]) {
        return Some(RESERVED_REASON);
    }
    if !is_dir && !exists && !files_allowed {
        return Some(ROOT_FILE_REASON);
    }
    None
}

/// 一覧から隠す内部用の名前か。
pub fn is_internal(name: &str) -> bool {
    name.starts_with(".disnans-") || name.eq_ignore_ascii_case(crate::shared_storage::MARKER)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_names_are_valid() {
        for n in [
            "a.txt",
            "report 2026.pdf",
            "日本語.png",
            ".bashrc",
            "a",
            "x.tar.gz",
            "中 文",
        ] {
            assert!(valid_name(n), "{n}");
        }
    }

    #[test]
    fn traversal_and_separators_are_refused() {
        for n in [
            "",
            ".",
            "..",
            "a/b",
            "a\\b",
            "/etc",
            "..\\x",
            "a\0b",
            "new\nline",
        ] {
            assert!(!valid_name(n), "{n:?}");
        }
    }

    #[test]
    fn windows_unsafe_names_are_refused() {
        for n in [
            "a:b",
            "a*b",
            "a?b",
            "a\"b",
            "a<b",
            "a>b",
            "a|b",
            "trailing.",
            "trailing ",
            " lead",
            "CON",
            "con.txt",
            "NUL.tar.gz",
            "COM1",
            "lpt9.log",
        ] {
            assert!(!valid_name(n), "{n}");
        }
        // 予約名に似ているが違うもの
        assert!(valid_name("CONTACT.txt"));
        assert!(valid_name("COM10"));
    }

    #[test]
    fn internal_names_and_long_names_are_refused() {
        assert!(!valid_name(".disnans-tmp-01ABC"));
        assert!(is_internal(".disnans-tmp-01ABC"));
        assert!(!is_internal(".hidden"));
        assert!(!valid_name(&"a".repeat(256)));
        assert!(valid_name(&"a".repeat(255)));
    }
}
