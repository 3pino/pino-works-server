//! 添付の別名（`attachments/` での名前）。
//!
//! 別名は `files.file_name` に入り、生きている添付の中で大文字小文字を区別せず一意。
//! 比較のキーは `files.alias_key`（Unicode の小文字化）。一意性は DB の部分インデックスでも守る。
//! 同名があれば `name (2).ext`、`name (3).ext`…（Windows 流）。

use unicode_normalization::UnicodeNormalization;

/// ext4 のファイル名の上限（文字数ではなくバイト数）。
pub(crate) const MAX_BYTES: usize = 255;

/// 比較のキー（大文字小文字を区別しない）。
pub fn key(name: &str) -> String {
    name.to_lowercase()
}

/// 添付の名前に書けない文字（リンクの書き方 `[文字](パス)` `[[パス|別名]]` と衝突するため）。
pub const FORBIDDEN: &[char] = &['[', ']', '|'];

/// 名前に禁止の文字が無いか。
pub fn is_clean(name: &str) -> bool {
    !name.contains(FORBIDDEN)
}

/// 実ファイルにできる名前か。内部用の接頭辞は大文字小文字を問わず予約する。
pub(crate) fn portable_name(name: &str) -> bool {
    crate::webdav::names::valid_name(name) && !name.to_ascii_lowercase().starts_with(".disnans-")
}

/// 実ファイル名の衝突判定。既存の DB の別名キーは書き換えずに比較する。
pub(crate) fn name_key(name: &str) -> String {
    key(name).nfc().collect()
}

/// 共有済み添付の移行と新規アップロードで使うファイル名。
pub(crate) fn portable(name: &str) -> String {
    let normalized: String = name
        .nfc()
        .map(|c| {
            if c.is_control() || "<>:\"/\\|?*[]".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let cleaned = normalized.trim().trim_end_matches(['.', ' ']);
    let base = if cleaned.is_empty() { "file" } else { cleaned };
    let fitted = fit(base, "");
    if portable_name(&fitted) {
        fitted
    } else {
        fit(&format!("_{fitted}"), "")
    }
}

pub(crate) fn portable_numbered(base: &str, n: usize) -> String {
    fit(base, &format!(" ({n})"))
}

fn fit(name: &str, suffix: &str) -> String {
    if suffix.is_empty() && name.len() <= MAX_BYTES {
        return name.to_owned();
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 && name.len() - i <= 32 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    let bound = MAX_BYTES - suffix.len() - ext.len();
    let stem = &stem[..stem.floor_char_boundary(bound.min(stem.len()))];
    format!("{}{suffix}{ext}", stem.trim_end_matches(['.', ' ']))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portable_names_reserve_nothing_and_fit_on_ext4() {
        assert_eq!(portable("[x].txt"), "_x_.txt");
        assert_eq!(portable("か\u{3099}.txt"), "が.txt");
        assert_eq!(portable("CON.txt"), "_CON.txt");
        assert_eq!(portable(".DISNANS-here"), "_.DISNANS-here");
        let long = portable(&format!("{}.pdf", "あ".repeat(120)));
        let numbered = portable_numbered(&long, 2);
        assert!(long.ends_with(".pdf") && numbered.ends_with(" (2).pdf"));
        assert!([long, numbered]
            .iter()
            .all(|name| portable_name(name) && name.len() <= MAX_BYTES));
    }

    #[test]
    fn the_key_ignores_case_and_follows_unicode() {
        assert_eq!(key("Photo.PNG"), key("photo.png"));
        assert_eq!(key("Ä.txt"), key("ä.txt"));
    }
}
