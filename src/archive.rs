//! Archive extraction for XunCode language installs, rootfs bootstrap and
//! plugin packages. Supports `.tar`, `.tar.gz`/`.tgz`, `.tar.xz`/`.txz` and
//! `.zip`, sniffing magic bytes first so extension-less downloads work too.

use std::fs::{self, File};
use std::io::{BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArchiveKind {
    Tar,
    Gzip,
    Xz,
    Zip,
}

fn detect_kind(path: &Path) -> Result<ArchiveKind, String> {
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let mut head = [0u8; 6];
    let read = file.read(&mut head).map_err(|e| e.to_string())?;
    if read >= 2 && head[0] == 0x1f && head[1] == 0x8b {
        return Ok(ArchiveKind::Gzip);
    }
    if read >= 6 && head[..6] == [0xFD, 0x37, 0x7A, 0x58, 0x5A, 0x00] {
        return Ok(ArchiveKind::Xz);
    }
    if read >= 4
        && head[0] == b'P'
        && head[1] == b'K'
        && ((head[2] == 0x03 && head[3] == 0x04)
            || (head[2] == 0x05 && head[3] == 0x06)
            || (head[2] == 0x07 && head[3] == 0x08))
    {
        return Ok(ArchiveKind::Zip);
    }
    if file.seek(SeekFrom::Start(257)).is_ok() {
        let mut magic = [0u8; 5];
        if file.read_exact(&mut magic).is_ok() && &magic == b"ustar" {
            return Ok(ArchiveKind::Tar);
        }
    }
    let lower = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        return Ok(ArchiveKind::Gzip);
    }
    if lower.ends_with(".tar.xz") || lower.ends_with(".txz") {
        return Ok(ArchiveKind::Xz);
    }
    if lower.ends_with(".zip") {
        return Ok(ArchiveKind::Zip);
    }
    if lower.ends_with(".tar") {
        return Ok(ArchiveKind::Tar);
    }
    Err(format!("Unsupported archive format: {}", path.display()))
}

fn unpack_tar<R: Read>(mut archive: tar::Archive<R>, dest: &Path) -> Result<usize, String> {
    // Defer directory entries so restrictive directory modes don't block
    // writing their children (mirrors tar-rs `Archive::unpack`).
    let mut directories = Vec::new();
    let mut count = 0usize;
    for entry in archive.entries().map_err(|e| e.to_string())? {
        let mut entry = entry.map_err(|e| e.to_string())?;
        if entry.header().entry_type().is_dir() {
            directories.push(entry);
            continue;
        }
        if entry.unpack_in(dest).map_err(|e| e.to_string())? {
            count += 1;
        }
    }
    directories.sort_by(|a, b| b.path_bytes().cmp(&a.path_bytes()));
    for mut entry in directories {
        if entry.unpack_in(dest).map_err(|e| e.to_string())? {
            count += 1;
        }
    }
    Ok(count)
}

fn sanitize_zip_path(name: &str) -> Option<PathBuf> {
    let normalized = name.replace('\\', "/");
    let mut out = PathBuf::new();
    for comp in Path::new(&normalized).components() {
        match comp {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

fn extract_zip(src: &Path, dest: &Path) -> Result<usize, String> {
    let file = File::open(src).map_err(|e| e.to_string())?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
    let mut count = 0usize;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).map_err(|e| e.to_string())?;
        let Some(rel) = sanitize_zip_path(entry.name()) else {
            continue;
        };
        let out = dest.join(rel);
        if entry.is_dir() {
            fs::create_dir_all(&out).map_err(|e| e.to_string())?;
            count += 1;
            continue;
        }
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut out_file = File::create(&out).map_err(|e| e.to_string())?;
        std::io::copy(&mut entry, &mut out_file).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Some(mode) = entry.unix_mode() {
                let _ = fs::set_permissions(&out, fs::Permissions::from_mode(mode & 0o777));
            }
        }
        count += 1;
    }
    Ok(count)
}

/// Extracts `archive_path` into `out_dir` (created if needed) and returns the
/// number of extracted entries.
pub fn extract_archive(archive_path: &str, out_dir: &str) -> Result<usize, String> {
    let src = Path::new(archive_path);
    let meta = fs::metadata(src).map_err(|e| format!("archive not found: {e}"))?;
    if !meta.is_file() {
        return Err(format!("archive is not a file: {archive_path}"));
    }
    let dest = Path::new(out_dir);
    fs::create_dir_all(dest).map_err(|e| e.to_string())?;

    match detect_kind(src)? {
        ArchiveKind::Zip => extract_zip(src, dest),
        ArchiveKind::Tar => {
            let file = File::open(src).map_err(|e| e.to_string())?;
            let archive = tar::Archive::new(BufReader::new(file));
            unpack_tar(archive, dest)
        }
        ArchiveKind::Gzip => {
            let file = File::open(src).map_err(|e| e.to_string())?;
            let decoder = flate2::read::GzDecoder::new(BufReader::new(file));
            let archive = tar::Archive::new(decoder);
            unpack_tar(archive, dest)
        }
        ArchiveKind::Xz => {
            let file = File::open(src).map_err(|e| e.to_string())?;
            let mut reader = BufReader::new(file);
            let mut tar_bytes = Vec::new();
            lzma_rs::xz_decompress(&mut reader, &mut tar_bytes)
                .map_err(|e| format!("xz decompression failed: {e:?}"))?;
            let archive = tar::Archive::new(Cursor::new(tar_bytes));
            unpack_tar(archive, dest)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "xuncode_archive_{tag}_{}_{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn build_tar_gz(path: &Path) {
        let file = File::create(path).unwrap();
        let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
        let mut builder = tar::Builder::new(encoder);

        let data = b"hello rootfs";
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        builder
            .append_data(&mut header, "bin/busybox", &data[..])
            .unwrap();

        let mut link_header = tar::Header::new_gnu();
        link_header.set_entry_type(tar::EntryType::Symlink);
        link_header.set_size(0);
        link_header.set_mode(0o777);
        link_header.set_cksum();
        builder
            .append_link(&mut link_header, "bin/sh", "/bin/busybox")
            .unwrap();

        builder.into_inner().unwrap().finish().unwrap();
    }

    #[test]
    fn extracts_tar_gz_with_symlink() {
        let dir = temp_dir("tgz");
        let archive = dir.join("rootfs.tar.gz");
        let out = dir.join("out");
        build_tar_gz(&archive);

        let count = extract_archive(
            archive.to_str().unwrap(),
            out.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(count, 2);
        assert_eq!(
            fs::read_to_string(out.join("bin/busybox")).unwrap(),
            "hello rootfs"
        );
        let meta = fs::symlink_metadata(out.join("bin/sh")).unwrap();
        assert!(meta.file_type().is_symlink());
        #[cfg(unix)]
        assert_eq!(
            fs::read_link(out.join("bin/sh")).unwrap(),
            PathBuf::from("/bin/busybox")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extracts_zip_and_skips_path_traversal() {
        let dir = temp_dir("zip");
        let archive = dir.join("plugin.zip");
        {
            let file = File::create(&archive).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            let opts = || {
                zip::write::FileOptions::default()
                    .compression_method(zip::CompressionMethod::Stored)
            };
            writer.start_file("plugin/main.js", opts()).unwrap();
            writer.write_all(b"console.log('hi');").unwrap();
            writer.start_file("../escape.txt", opts()).unwrap();
            writer.write_all(b"evil").unwrap();
            writer.finish().unwrap();
        }
        let out = dir.join("out");
        let count = extract_archive(
            archive.to_str().unwrap(),
            out.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(count, 1);
        assert_eq!(
            fs::read_to_string(out.join("plugin/main.js")).unwrap(),
            "console.log('hi');"
        );
        assert!(!dir.join("escape.txt").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extracts_tar_xz_and_sniffs_extensionless_archives() {
        let dir = temp_dir("xz");
        let bytes = {
            let mut builder = tar::Builder::new(Vec::new());
            let data = b"#!/bin/sh\necho ok\n";
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder.append_data(&mut header, "bin/tool", &data[..]).unwrap();
            builder.into_inner().unwrap()
        };
        let xz_path = dir.join("lang.tar.xz");
        {
            let mut input = &bytes[..];
            let mut out = Vec::new();
            lzma_rs::xz_compress(&mut input, &mut out).unwrap();
            fs::write(&xz_path, out).unwrap();
        }
        let out_xz = dir.join("out-xz");
        let count = extract_archive(xz_path.to_str().unwrap(), out_xz.to_str().unwrap()).unwrap();
        assert_eq!(count, 1);
        assert_eq!(
            fs::read_to_string(out_xz.join("bin/tool")).unwrap(),
            "#!/bin/sh\necho ok\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(out_xz.join("bin/tool"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o111, 0o111);
        }

        // Archive without a helpful extension is detected by magic bytes.
        let gz_path = dir.join("rootfs.archive");
        build_tar_gz(&gz_path);
        let out_sniff = dir.join("out-sniff");
        let count =
            extract_archive(gz_path.to_str().unwrap(), out_sniff.to_str().unwrap()).unwrap();
        assert_eq!(count, 2);
        assert_eq!(
            fs::read_to_string(out_sniff.join("bin/busybox")).unwrap(),
            "hello rootfs"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitize_rejects_absolute_and_parent_paths() {
        assert!(sanitize_zip_path("../evil").is_none());
        assert!(sanitize_zip_path("/etc/passwd").is_none());
        assert!(sanitize_zip_path("a/../../b").is_none());
        assert_eq!(
            sanitize_zip_path("a/./b.txt"),
            Some(PathBuf::from("a/b.txt"))
        );
    }
}
