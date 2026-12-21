//! Extract finished archives.
//!
//! `.zip` is handled natively (including password-protected files). Everything
//! else goes to `7z` when it is installed, otherwise to the `tar.exe` that ships
//! with Windows 10 and later (which reads tar, gz, bz2, xz, 7z and most others).

use std::fs::File;
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, bail};

const EXTS: &[&str] = &["zip", "7z", "rar", "tar", "tgz", "tbz", "tbz2", "txz", "gz", "bz2", "xz", "zst", "lzma", "cab", "iso"];

/// Does the name look like an archive we can extract?
pub fn is_archive(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.rsplit_once('.').is_some_and(|(stem, ext)| {
        // A bare `.gz`/`.bz2`/`.xz` that isn't a tar is a single compressed file: skip those.
        let single = matches!(ext, "gz" | "bz2" | "xz" | "zst" | "lzma");
        EXTS.contains(&ext) && (!single || stem.ends_with(".tar"))
    })
}

/// Folder name used for the extracted files: the archive name without its extension(s).
fn folder_stem(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    for double in [".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst", ".tar.lzma"] {
        if lower.ends_with(double) {
            return name[..name.len() - double.len()].to_string();
        }
    }
    name.rsplit_once('.').map(|(s, _)| s.to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| name.to_string())
}

fn unique_dir(parent: &Path, stem: &str) -> PathBuf {
    let first = parent.join(stem);
    if !first.exists() {
        return first;
    }
    (1..10_000).map(|i| parent.join(format!("{stem} ({i})"))).find(|p| !p.exists()).unwrap_or(first)
}

/// Extract `archive` into a new folder beside it and return that folder.
/// Blocking: call from `spawn_blocking`.
pub fn extract(archive: &Path, passwords: &[String]) -> anyhow::Result<PathBuf> {
    let name = archive.file_name().and_then(|n| n.to_str()).context("bad archive name")?;
    if !is_archive(name) {
        bail!("not a supported archive: {name}");
    }
    let parent = archive.parent().unwrap_or(Path::new("."));
    let dest = unique_dir(parent, &folder_stem(name));
    std::fs::create_dir_all(&dest)?;
    let result = if name.to_ascii_lowercase().ends_with(".zip") { extract_zip(archive, &dest, passwords) } else { extract_external(archive, &dest, passwords) };
    if let Err(e) = result {
        // Don't leave a half-extracted folder behind.
        let _ = std::fs::remove_dir_all(&dest);
        return Err(e);
    }
    Ok(dest)
}

fn extract_zip(archive: &Path, dest: &Path, passwords: &[String]) -> anyhow::Result<()> {
    let mut zip = zip::ZipArchive::new(BufReader::new(File::open(archive)?)).context("read zip")?;
    // Find the password once, on the first encrypted entry.
    let mut password: Option<String> = None;
    let mut need_password = false;
    for i in 0..zip.len() {
        if zip.by_index_raw(i)?.encrypted() {
            need_password = true;
            for pw in passwords {
                if zip.by_index_decrypt(i, pw.as_bytes()).is_ok() {
                    password = Some(pw.clone());
                    break;
                }
            }
            break;
        }
    }
    if need_password && password.is_none() {
        bail!("the archive is password protected (add passwords in Settings → Archives)");
    }
    for i in 0..zip.len() {
        let encrypted = zip.by_index_raw(i)?.encrypted();
        let mut entry = match (&password, encrypted) {
            (Some(pw), true) => zip.by_index_decrypt(i, pw.as_bytes()).map_err(|e| anyhow::anyhow!("wrong password: {e}"))?,
            _ => zip.by_index(i)?,
        };
        // `enclosed_name` rejects `..` and absolute paths (zip-slip).
        let Some(rel) = entry.enclosed_name() else { continue };
        let out = dest.join(rel);
        if entry.is_dir() {
            std::fs::create_dir_all(&out)?;
            continue;
        }
        if let Some(p) = out.parent() {
            std::fs::create_dir_all(p)?;
        }
        let mut f = File::create(&out).with_context(|| format!("create {}", out.display()))?;
        io::copy(&mut entry, &mut f).with_context(|| format!("extract {}", out.display()))?;
    }
    Ok(())
}

fn find_7z() -> Option<PathBuf> {
    let mut candidates = vec![PathBuf::from("7z")];
    for var in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(pf) = std::env::var_os(var) {
            candidates.push(Path::new(&pf).join("7-Zip").join("7z.exe"));
        }
    }
    candidates.into_iter().find(|c| Command::new(c).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok())
}

fn run(mut c: Command) -> anyhow::Result<()> {
    c.stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let o = c.output().context("start extractor")?;
    if o.status.success() {
        return Ok(());
    }
    let msg = String::from_utf8_lossy(if o.stderr.is_empty() { &o.stdout } else { &o.stderr }).trim().to_string();
    bail!("{}", msg.lines().last().unwrap_or("extractor failed"))
}

fn extract_external(archive: &Path, dest: &Path, passwords: &[String]) -> anyhow::Result<()> {
    if let Some(sz) = find_7z() {
        let attempt = |pw: Option<&str>| {
            let mut c = Command::new(&sz);
            c.arg("x").arg("-y").arg(format!("-o{}", dest.display()));
            // `-p` with nothing after it would prompt; only pass it with a real password.
            if let Some(p) = pw {
                c.arg(format!("-p{p}"));
            }
            c.arg(archive);
            run(c)
        };
        let mut last = match attempt(None) {
            Ok(()) => return Ok(()),
            Err(e) => e,
        };
        for pw in passwords {
            match attempt(Some(pw)) {
                Ok(()) => return Ok(()),
                Err(e) => last = e,
            }
        }
        return Err(last);
    }
    let mut c = Command::new("tar");
    c.arg("-xf").arg(archive).arg("-C").arg(dest);
    run(c).context("7-Zip is not installed and tar could not extract this archive")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ui-arch-{tag}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn make_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let mut w = zip::ZipWriter::new(File::create(path).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        for (name, data) in entries {
            w.start_file(*name, opts).unwrap();
            w.write_all(data).unwrap();
        }
        w.finish().unwrap();
    }

    #[test]
    fn recognises_archives() {
        assert!(is_archive("a.ZIP"));
        assert!(is_archive("a.tar.gz"));
        assert!(is_archive("a.7z"));
        assert!(!is_archive("movie.mp4"));
        assert!(!is_archive("notes.gz"), "a bare .gz is one compressed file, not a folder of files");
        assert_eq!(folder_stem("pack.tar.gz"), "pack");
        assert_eq!(folder_stem("pack.zip"), "pack");
    }

    #[test]
    fn extracts_zip_next_to_archive() {
        let dir = tmp("zip");
        let z = dir.join("pack.zip");
        make_zip(&z, &[("a.txt", b"hello"), ("sub/b.txt", b"world")]);
        let out = extract(&z, &[]).unwrap();
        assert_eq!(out, dir.join("pack"));
        assert_eq!(std::fs::read(out.join("a.txt")).unwrap(), b"hello");
        assert_eq!(std::fs::read(out.join("sub/b.txt")).unwrap(), b"world");
        // A second extraction doesn't overwrite the first.
        let out2 = extract(&z, &[]).unwrap();
        assert_eq!(out2, dir.join("pack (1)"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn zip_slip_entries_are_skipped() {
        let dir = tmp("slip");
        let z = dir.join("evil.zip");
        make_zip(&z, &[("../escaped.txt", b"x"), ("ok.txt", b"y")]);
        let out = extract(&z, &[]).unwrap();
        assert!(out.join("ok.txt").exists());
        assert!(!dir.join("escaped.txt").exists(), "must not write outside the target folder");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn password_protected_zip_uses_saved_passwords() {
        let dir = tmp("pw");
        let z = dir.join("secret.zip");
        let mut w = zip::ZipWriter::new(File::create(&z).unwrap());
        let opts = zip::write::SimpleFileOptions::default().with_aes_encryption(zip::AesMode::Aes256, "hunter2");
        w.start_file("s.txt", opts).unwrap();
        w.write_all(b"top secret").unwrap();
        w.finish().unwrap();

        assert!(extract(&z, &[]).is_err(), "no password: refuse");
        assert!(extract(&z, &["nope".into()]).is_err(), "wrong password: refuse");
        assert!(!dir.join("secret").exists(), "failed extraction leaves no folder behind");
        let out = extract(&z, &["nope".into(), "hunter2".into()]).unwrap();
        assert_eq!(std::fs::read(out.join("s.txt")).unwrap(), b"top secret");
        let _ = std::fs::remove_dir_all(dir);
    }
}
