//! PDF の 1 ページ目のサムネイル（長辺 480px の WebP）。poppler の `pdftoppm` で描く。
//!
//! - 画面側で pdf.js を動かさずに済む（一覧に PDF が並んでも軽い。大きい PDF・デバイスの描画の癖に左右されない）。
//! - `pdftoppm` が入っていなければ作らない（警告を 1 回だけ出す）。作れなかったときは、画面が従来の方法に戻る。
//! - PDF かどうかは、拡張子や Content-Type ではなく中身（先頭 1KB の `%PDF-`）で決める。
//! - 外のプログラムを動かすので、時間の上限を付ける（超えたら止める）。
//!
//! CPU と時間を使うので、呼び出し側で `spawn_blocking` すること。

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::image_proc;

/// 動かすプログラム（poppler-utils）。
const PROGRAM: &str = "pdftoppm";
/// 1 回に使ってよい時間。
const TIMEOUT: Duration = Duration::from_secs(20);
/// 一時ファイルの名前に使う通し番号。
static COUNTER: AtomicU64 = AtomicU64::new(0);
/// `pdftoppm` が無いと警告したか（1 回だけ出す）。
static WARNED: AtomicBool = AtomicBool::new(false);

/// 中身が PDF か（先頭 1KB のどこかに `%PDF-` がある。仕様が許す、先頭の余白に合わせる）。
pub fn is_pdf(path: &Path) -> bool {
    let mut head = [0u8; 1024];
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let n = file.read(&mut head).unwrap_or(0);
    head[..n].windows(5).any(|w| w == b"%PDF-")
}

/// 名前が PDF らしいか（バックグラウンドで作る対象を、DB の行から絞るため。決めるのは中身）。
pub fn named_like_pdf(file_name: &str, mime: &str) -> bool {
    mime == "application/pdf" || file_name.to_ascii_lowercase().ends_with(".pdf")
}

/// `src` の 1 ページ目を、サムネイルとして `dest` に書く。`scratch` は途中のファイルを置くフォルダ。
///
/// 作りかけの `dest` は残さない（一時ファイルに書いて、最後に rename する）。
pub fn render(src: &Path, dest: &Path, scratch: &Path) -> Result<(), String> {
    let work = scratch.join(format!(
        ".pdfthumb-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let png = work.with_extension("png");
    let result = render_inner(src, dest, &work, &png);
    let _ = std::fs::remove_file(&png);
    result
}

fn render_inner(src: &Path, dest: &Path, work: &Path, png: &Path) -> Result<(), String> {
    run(src, work)?;
    let image = image::open(png).map_err(|e| format!("pdftoppm の出力を読めません: {e}"))?;
    let thumb = image_proc::thumbnail(&image)?;
    let part = work.with_extension("webp");
    std::fs::write(&part, &thumb.data).map_err(|e| e.to_string())?;
    std::fs::rename(&part, dest).map_err(|e| {
        let _ = std::fs::remove_file(&part);
        e.to_string()
    })
}

/// `pdftoppm` を動かして、`<out>.png` に 1 ページ目を書く。
fn run(src: &Path, out: &Path) -> Result<(), String> {
    let mut child = Command::new(PROGRAM)
        .args(["-f", "1", "-l", "1", "-scale-to"])
        .arg(image_proc::THUMB_EDGE.to_string())
        .args(["-png", "-singlefile"])
        .arg(src)
        .arg(out)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound
                && !WARNED.swap(true, Ordering::Relaxed)
            {
                tracing::warn!(
                    "{PROGRAM} がありません。PDF のサムネイルは作りません（poppler-utils をインストールしてください）"
                );
            }
            format!("{PROGRAM} を動かせません: {e}")
        })?;

    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() > TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "{PROGRAM} が {} 秒で終わりません",
                    TIMEOUT.as_secs()
                ));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => return Err(e.to_string()),
        }
    };
    if status.success() {
        Ok(())
    } else {
        Err(format!("{PROGRAM} が失敗しました（{status}）"))
    }
}

/// 置き場の中の、このファイルのサムネイルの名前（場所と、更新日時・大きさで決まる）。
///
/// 同じ場所のファイルが変わると名前も変わるので、古いサムネイルを返すことはない。
pub fn cache_path(dir: &Path, real: &Path, modified_ms: i64, size: u64) -> PathBuf {
    dir.join(format!("{}-{modified_ms}-{size}.webp", key_of(real)))
}

/// 場所から決まる名前の前半（古い版を消すときの目印にもなる）。
fn key_of(real: &Path) -> String {
    let digest = Sha256::digest(real.to_string_lossy().as_bytes());
    digest[..12].iter().map(|b| format!("{b:02x}")).collect()
}

/// 同じ場所の、古い版のサムネイルを消す（`keep` は残す）。
pub fn remove_stale(dir: &Path, real: &Path, keep: &Path) {
    let prefix = format!("{}-", key_of(real));
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if path != keep && name.to_string_lossy().starts_with(&prefix) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// 置き場の中の、`max_age` より古いサムネイルを消す（もう開かれないファイルの分。要るものは、次に頼まれたとき作り直す）。
pub fn sweep(dir: &Path, max_age: Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > max_age);
        if old && std::fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1 ページだけの最小の PDF（xref も正しく作る）。
    fn minimal_pdf() -> Vec<u8> {
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] >>".to_owned(),
        ];
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
        }
        let xref = out.len();
        out.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
        );
        for offset in offsets {
            out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        out
    }

    fn poppler_installed() -> bool {
        Command::new(PROGRAM)
            .arg("-v")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok()
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pdf-thumb-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn decides_by_content() {
        let dir = temp_dir("content");
        let pdf = dir.join("a.bin");
        std::fs::write(&pdf, minimal_pdf()).unwrap();
        assert!(is_pdf(&pdf));
        // 先頭に余白があっても PDF
        std::fs::write(&pdf, [b"\n\n  ".as_slice(), &minimal_pdf()].concat()).unwrap();
        assert!(is_pdf(&pdf));
        let text = dir.join("a.pdf");
        std::fs::write(&text, "hello").unwrap();
        assert!(!is_pdf(&text), "拡張子では決めない");
        assert!(!is_pdf(&dir.join("none.pdf")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn names_that_look_like_pdf() {
        assert!(named_like_pdf("A.PDF", "application/octet-stream"));
        assert!(named_like_pdf("noext", "application/pdf"));
        assert!(!named_like_pdf("a.txt", "text/plain"));
    }

    #[test]
    fn cache_name_follows_the_file() {
        let dir = Path::new("/c");
        let a = Path::new("/data/shared/a.pdf");
        assert_eq!(cache_path(dir, a, 1, 2), cache_path(dir, a, 1, 2));
        assert_ne!(
            cache_path(dir, a, 1, 2),
            cache_path(dir, a, 3, 2),
            "更新日時"
        );
        assert_ne!(cache_path(dir, a, 1, 2), cache_path(dir, a, 1, 3), "大きさ");
        assert_ne!(
            cache_path(dir, a, 1, 2),
            cache_path(dir, Path::new("/data/shared/b.pdf"), 1, 2),
            "場所"
        );
    }

    #[test]
    fn removes_only_the_old_versions_of_the_same_file() {
        let dir = temp_dir("stale");
        let a = Path::new("/data/shared/a.pdf");
        let b = Path::new("/data/shared/b.pdf");
        let (old, new, other) = (
            cache_path(&dir, a, 1, 10),
            cache_path(&dir, a, 2, 10),
            cache_path(&dir, b, 1, 10),
        );
        for p in [&old, &new, &other] {
            std::fs::write(p, "x").unwrap();
        }
        remove_stale(&dir, a, &new);
        assert!(!old.exists());
        assert!(new.exists());
        assert!(other.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sweeps_only_old_files() {
        let dir = temp_dir("sweep");
        let (old, fresh) = (dir.join("old.webp"), dir.join("fresh.webp"));
        std::fs::write(&old, "x").unwrap();
        std::fs::write(&fresh, "x").unwrap();
        // 更新日時を 2 時間前にする
        let two_hours_ago = std::time::SystemTime::now() - Duration::from_secs(2 * 3600);
        File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(two_hours_ago)
            .unwrap();
        assert_eq!(sweep(&dir, Duration::from_secs(3600)), 1);
        assert!(!old.exists());
        assert!(fresh.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn renders_the_first_page() {
        if !poppler_installed() {
            eprintln!("pdftoppm が無いので、この試験は飛ばします");
            return;
        }
        let dir = temp_dir("render");
        let (src, dest) = (dir.join("a.pdf"), dir.join("a.webp"));
        std::fs::write(&src, minimal_pdf()).unwrap();
        render(&src, &dest, &dir).unwrap();
        let bytes = std::fs::read(&dest).unwrap();
        assert_eq!(&bytes[..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WEBP");
        let img = image::load_from_memory_with_format(&bytes, image::ImageFormat::WebP).unwrap();
        // 200x100 のページを、長辺 480 に合わせる（短い辺は、poppler が切り上げることがある）
        assert_eq!(img.width(), 480);
        assert!((240..=241).contains(&img.height()), "{}", img.height());
        // 途中のファイルは残さない
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left.len(), 2, "{left:?}");

        // PDF でないものは、失敗して dest を作らない
        let bad = dir.join("bad.pdf");
        std::fs::write(&bad, "not a pdf").unwrap();
        let none = dir.join("none.webp");
        assert!(render(&bad, &none, &dir).is_err());
        assert!(!none.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
