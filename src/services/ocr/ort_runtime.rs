//! ONNX Runtime 动态库：按需下载 + `ort::init_from`。
//!
//! 默认不把 Runtime 静态链进安装包（Cargo `load-dynamic`）。
//! 用户在设置中点击下载后，将 Microsoft 官方预编译库解压到缓存目录，
//! 再在首次 OCR 前加载。
//!
//! 完整性：
//! - 下载时边写边算 SHA-256，与内嵌的官方 release 资产哈希比对，不一致则删除重下；
//! - 每次加载前都会重新校验缓存归档的 SHA-256，并从已校验的归档重新解压出库文件，
//!   确保 `dlopen` 的二进制一定来自该归档（防止缓存目录中的库文件被替换）；
//! - 归档哈希取自 GitHub Release API 的 asset `digest` 字段（v1.24.2）。

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};
use parking_lot::Mutex;
use sha2::{Digest, Sha256};

use crate::app::paths;

/// 与 `ort` 2.0.0-rc.12 / ONNX Runtime API 24 对齐。
pub const ORT_VERSION: &str = "1.24.2";

static LOADED: AtomicBool = AtomicBool::new(false);
static DOWNLOAD_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrtStatus {
    /// 本平台无可用预编译包（例如较新的 Intel macOS）。
    Unsupported,
    /// 缓存中尚无已校验的归档 / dylib。
    Missing,
    /// 缓存中已有归档与 dylib，进程内尚未 `init_from`（真正加载前会再校验归档哈希）。
    Downloaded,
    /// 已成功加载进当前进程。
    Ready,
}

struct Dist {
    /// GitHub release 资源文件名。
    asset: &'static str,
    /// 解压后主库相对路径（相对归档根目录）。
    lib_rel: &'static str,
    /// 官方 release 资产 SHA-256（GitHub Release API asset `digest`，v1.24.2）。
    sha256: &'static str,
}

fn dist_for_host() -> Option<Dist> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Some(Dist {
            asset: "onnxruntime-osx-arm64-1.24.2.tgz",
            lib_rel: "lib/libonnxruntime.dylib",
            sha256: "0af4fa503e8ea285245b47ee42d0a7461b8156a81270857da0c1d4ecf858abde",
        }),
        ("linux", "x86_64") => Some(Dist {
            asset: "onnxruntime-linux-x64-1.24.2.tgz",
            lib_rel: "lib/libonnxruntime.so",
            sha256: "43725474ba5663642e17684717946693850e2005efbd724ac72da278fead25e6",
        }),
        ("linux", "aarch64") => Some(Dist {
            asset: "onnxruntime-linux-aarch64-1.24.2.tgz",
            lib_rel: "lib/libonnxruntime.so",
            sha256: "6715b3d19965a2a6981e78ed4ba24f17a8c30d2d26420dbed10aac7ceca0085e",
        }),
        ("windows", "x86_64") => Some(Dist {
            asset: "onnxruntime-win-x64-1.24.2.zip",
            lib_rel: "lib/onnxruntime.dll",
            sha256: "8e3e9c826375352e29cb2614fe44f3d7a4b0ff7b8028ad7a456af9d949a7e8b0",
        }),
        ("windows", "aarch64") => Some(Dist {
            asset: "onnxruntime-win-arm64-1.24.2.zip",
            lib_rel: "lib/onnxruntime.dll",
            sha256: "dd8180d98e5a0ead7ead99029acc80b86a8b905b9aba4cc978e388039bb5823b",
        }),
        _ => None,
    }
}

fn install_root() -> PathBuf {
    let dir = paths::cache_dir().join("onnxruntime").join(ORT_VERSION);
    let _ = fs::create_dir_all(&dir);
    dir
}

/// 缓存中的主库路径（未必已存在）。
pub fn dylib_path() -> Option<PathBuf> {
    let dist = dist_for_host()?;
    Some(install_root().join(Path::new(dist.lib_rel).file_name()?))
}

fn archive_path(dist: &Dist) -> PathBuf {
    install_root().join(dist.asset)
}

pub fn status() -> OrtStatus {
    let Some(dist) = dist_for_host() else {
        return OrtStatus::Unsupported;
    };
    if LOADED.load(Ordering::SeqCst) {
        return OrtStatus::Ready;
    }
    // 这里只做元数据检查（UI 频繁调用，不在此处反复算哈希）；
    // 真正加载前会强制校验归档哈希并从归档重新解压。
    match dylib_path() {
        Some(p) if p.is_file() && archive_path(&dist).is_file() => OrtStatus::Downloaded,
        _ => OrtStatus::Missing,
    }
}

pub fn status_label() -> &'static str {
    match status() {
        OrtStatus::Unsupported => "当前平台暂无预编译 ONNX Runtime",
        OrtStatus::Missing => "未下载（本地 OCR 不可用）",
        OrtStatus::Downloaded => "已下载，待加载",
        OrtStatus::Ready => "已就绪",
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 计算文件 SHA-256 并与期望值（十六进制，大小写不敏感）比较。
fn verify_sha256(path: &Path, expected_hex: &str) -> Result<bool> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual = hex_lower(&hasher.finalize());
    Ok(actual.eq_ignore_ascii_case(expected_hex))
}

/// 若已下载且归档校验通过则加载；未下载/归档损坏则返回错误（不自动联网）。
pub fn ensure_loaded() -> Result<()> {
    if LOADED.load(Ordering::SeqCst) {
        return Ok(());
    }
    let dist = dist_for_host().context("当前平台不支持本地 ONNX Runtime")?;
    let path = dylib_path().context("当前平台不支持本地 ONNX Runtime")?;
    let archive = archive_path(&dist);
    if !archive.is_file() {
        if path.is_file() {
            // 旧版本只保留了解压后的库、没有归档：无法校验完整性，需重新下载一次。
            bail!(
                "ONNX Runtime 缺少用于完整性校验的归档（{}）。请在 设置 → OCR 重新下载本地 OCR 引擎。",
                archive.display()
            );
        }
        bail!(
            "尚未下载 ONNX Runtime。请到设置 → OCR 点击「下载本地 OCR 引擎」。\n期望路径: {}",
            path.display()
        );
    }
    let _guard = DOWNLOAD_LOCK.lock();
    prepare_and_load(&dist, &archive, &path)
}

fn load_from_locked(path: &Path) -> Result<()> {
    if LOADED.load(Ordering::SeqCst) {
        return Ok(());
    }
    ort::init_from(path)
        .map_err(|e| anyhow::anyhow!("加载 ONNX Runtime 失败 ({}): {e}", path.display()))?
        .with_name("selection-translator")
        .with_telemetry(false)
        .commit();
    LOADED.store(true, Ordering::SeqCst);
    log::info!("ONNX Runtime 已加载: {}", path.display());
    Ok(())
}

/// 校验归档哈希 → 从归档重新解压库文件 → 加载。
fn prepare_and_load(dist: &Dist, archive: &Path, dest: &Path) -> Result<()> {
    if LOADED.load(Ordering::SeqCst) {
        return Ok(());
    }
    let ok = verify_sha256(archive, dist.sha256)
        .with_context(|| format!("读取归档失败: {}", archive.display()))?;
    if !ok {
        // 归档损坏或被篡改：清掉归档与已解压的库，拒绝加载。
        let _ = fs::remove_file(archive);
        let _ = fs::remove_file(dest);
        bail!(
            "ONNX Runtime 归档 SHA-256 校验失败（{}），已删除损坏文件，请重新下载。",
            archive.display()
        );
    }
    extract_libs(dist, archive)?;
    if !dest.is_file() {
        bail!("解压后未找到 {}", dest.display());
    }
    load_from_locked(dest)
}

/// 下载并解压官方预编译库到缓存；若已存在则校验后直接加载。
pub fn download_and_load() -> Result<PathBuf> {
    let dist = dist_for_host().context("当前平台不支持下载预编译 ONNX Runtime")?;
    let _guard = DOWNLOAD_LOCK.lock();

    let dest = dylib_path().expect("dist_for_host ok");
    let archive = archive_path(&dist);
    let archive_ok = archive.is_file() && verify_sha256(&archive, dist.sha256).unwrap_or(false);
    if !archive_ok {
        let _ = fs::remove_file(&archive);
        let url = format!(
            "https://github.com/microsoft/onnxruntime/releases/download/v{ORT_VERSION}/{}",
            dist.asset
        );
        log::info!("下载 ONNX Runtime: {url}");
        download_file(&url, &archive, dist.sha256).with_context(|| format!("下载失败: {url}"))?;
    }

    prepare_and_load(&dist, &archive, &dest)?;
    Ok(dest)
}

/// 删除已下载的 Runtime（不卸载已加载的进程内库）。
pub fn uninstall() -> Result<()> {
    let root = paths::cache_dir().join("onnxruntime").join(ORT_VERSION);
    if root.exists() {
        fs::remove_dir_all(&root)?;
    }
    Ok(())
}

/// 下载到 `.partial`，边写边算 SHA-256，校验通过才 rename 为正式文件。
fn download_file(url: &str, dest: &Path, expected_sha256: &str) -> Result<()> {
    let partial = dest.with_extension("partial");
    let _ = fs::remove_file(&partial);
    let resp = ureq::get(url)
        .call()
        .map_err(|e| anyhow::anyhow!("HTTP 请求失败: {e}"))?;
    let code = resp.status().as_u16();
    if !(200..300).contains(&code) {
        bail!("HTTP {code}");
    }
    let mut reader = resp.into_body().into_reader();
    let mut file = File::create(&partial)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])?;
        hasher.update(&buf[..n]);
    }
    file.flush()?;
    drop(file);

    let actual = hex_lower(&hasher.finalize());
    if !actual.eq_ignore_ascii_case(expected_sha256) {
        let _ = fs::remove_file(&partial);
        bail!("下载文件 SHA-256 校验失败: 期望 {expected_sha256}, 实际 {actual}，已删除");
    }
    fs::rename(&partial, dest)?;
    Ok(())
}

/// 从已校验的归档解压并把库文件（含同目录依赖）复制到安装目录。
fn extract_libs(dist: &Dist, archive: &Path) -> Result<()> {
    let root = install_root();
    let extract_dir = root.join("extract");
    let _ = fs::remove_dir_all(&extract_dir);
    fs::create_dir_all(&extract_dir)?;

    if dist.asset.ends_with(".zip") {
        #[cfg(windows)]
        extract_zip(archive, &extract_dir)?;
        #[cfg(not(windows))]
        bail!("zip 包仅在 Windows 目标上支持");
    } else {
        extract_tgz(archive, &extract_dir)?;
    }

    // 归档根目录名通常与 asset stem 一致
    let stem = dist.asset.trim_end_matches(".tgz").trim_end_matches(".zip");
    let lib_src = extract_dir.join(stem).join(dist.lib_rel);
    let lib_src = if lib_src.is_file() {
        lib_src
    } else {
        find_named(&extract_dir, Path::new(dist.lib_rel).file_name().unwrap())?
    };

    // 一并拷贝同目录下的依赖（providers_shared 等）
    let parent = lib_src.parent().context("归档内库文件路径异常")?;
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name();
        if name.to_string_lossy().contains("onnxruntime") {
            fs::copy(entry.path(), root.join(&name))?;
        }
    }

    let _ = fs::remove_dir_all(&extract_dir);
    Ok(())
}

fn extract_tgz(archive: &Path, dest: &Path) -> Result<()> {
    let file = File::open(archive)?;
    let dec = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(dec);
    archive.unpack(dest)?;
    Ok(())
}

#[cfg(windows)]
fn extract_zip(archive: &Path, dest: &Path) -> Result<()> {
    let file = File::open(archive)?;
    let mut zip = zip::ZipArchive::new(file)?;
    for i in 0..zip.len() {
        let mut file = zip.by_index(i)?;
        let out = dest.join(file.mangled_name());
        if file.name().ends_with('/') {
            fs::create_dir_all(&out)?;
            continue;
        }
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut outfile = File::create(&out)?;
        std::io::copy(&mut file, &mut outfile)?;
    }
    Ok(())
}

fn find_named(root: &Path, name: &std::ffi::OsStr) -> Result<PathBuf> {
    fn walk(dir: &Path, name: &std::ffi::OsStr) -> Option<PathBuf> {
        let entries = fs::read_dir(dir).ok()?;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.file_name() == Some(name) && path.is_file() {
                return Some(path);
            }
            if path.is_dir()
                && let Some(found) = walk(&path, name)
            {
                return Some(found);
            }
        }
        None
    }
    walk(root, name).with_context(|| format!("归档中未找到 {:?}", name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_dist_known_or_unsupported() {
        match dist_for_host() {
            Some(d) => {
                assert!(d.asset.contains("onnxruntime"));
                assert!(!d.lib_rel.is_empty());
                assert_eq!(d.sha256.len(), 64, "dist 必须带 64 位十六进制 SHA-256");
            }
            None => {
                // Intel macOS etc.
                assert_eq!(status(), OrtStatus::Unsupported);
            }
        }
    }

    #[test]
    fn verify_sha256_detects_mismatch() {
        let dir = std::env::temp_dir().join(format!("transel-ort-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let f = dir.join("data.bin");
        std::fs::write(&f, b"hello onnxruntime").unwrap();
        // SHA-256("hello onnxruntime")
        let expected = "0bf519aff3b0e02f57e68aace06a53620f2176814ea6473721c423ee042f79c4";
        assert!(verify_sha256(&f, expected).unwrap());
        // 大小写不敏感
        assert!(verify_sha256(&f, &expected.to_uppercase()).unwrap());
        // 任意一处不符都必须失败
        assert!(!verify_sha256(&f, "00").unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
