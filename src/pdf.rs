use anyhow::{bail, Context, Result};
#[cfg(not(target_os = "android"))]
use std::{fs::File, io::Read, process::Stdio, sync::atomic::Ordering, time::Instant};
use std::{path::Path, process::Command, sync::atomic::AtomicBool, time::Duration};
#[cfg(not(target_os = "android"))]
use wait_timeout::ChildExt;

#[derive(Debug)]
pub struct PdfInfo {
    pub pages: u32,
    pub author: String,
}

/// Poppler's binary RGB P6 subset. Validate before allocating the RGBA image.
#[cfg(any(not(target_os = "android"), test))]
fn decode_ppm(data: &[u8]) -> Result<image::RgbaImage> {
    let mut pos = 0;
    let mut token = || -> Result<&[u8]> {
        loop {
            while pos < data.len() && data[pos].is_ascii_whitespace() && pos < 1024 {
                pos += 1;
            }
            if data.get(pos) != Some(&b'#') {
                break;
            }
            while pos < data.len() && data[pos] != b'\n' && pos < 1024 {
                pos += 1;
            }
            if pos >= 1024 {
                bail!("PPM header exceeds limit");
            }
        }
        let start = pos;
        while pos < data.len() && !data[pos].is_ascii_whitespace() && pos < 1024 {
            pos += 1;
        }
        if pos == start || pos >= 1024 {
            bail!("Invalid PPM header");
        }
        Ok(&data[start..pos])
    };
    if token()? != b"P6" {
        bail!("Expected binary RGB PPM");
    }
    let width: u32 = std::str::from_utf8(token()?)?.parse()?;
    let height: u32 = std::str::from_utf8(token()?)?.parse()?;
    if token()? != b"255" {
        bail!("Unsupported PPM channel range");
    }
    if width == 0 || height == 0 || width > 4096 || height > 4096 {
        bail!("PPM dimensions exceed render limits");
    }
    // Exactly one delimiter: a pixel may itself be whitespace.
    match data.get(pos) {
        Some(b'\r') if data.get(pos + 1) == Some(&b'\n') => pos += 2,
        Some(c) if c.is_ascii_whitespace() => pos += 1,
        _ => bail!("Missing PPM raster separator"),
    }
    let length = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(3))
        .context("PPM dimensions overflow")?;
    if data.len().checked_sub(pos) != Some(length) {
        bail!("Truncated or oversized PPM raster");
    }
    let mut image = image::RgbaImage::new(width, height);
    for (rgb, rgba) in data[pos..].chunks_exact(3).zip(image.pixels_mut()) {
        *rgba = image::Rgba([rgb[0], rgb[1], rgb[2], 255]);
    }
    Ok(image)
}

#[cfg(not(target_os = "android"))]
pub fn run(command: &mut Command, cancel: &AtomicBool, timeout: Duration) -> Result<Vec<u8>> {
    run_with_raster(command, cancel, timeout, None)
}

#[cfg(not(target_os = "android"))]
fn run_with_raster(
    command: &mut Command,
    cancel: &AtomicBool,
    timeout: Duration,
    raster: Option<&Path>,
) -> Result<Vec<u8>> {
    let mut stdout = tempfile::tempfile()?;
    let mut stderr = tempfile::tempfile()?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(stdout.try_clone()?)
        .stderr(stderr.try_clone()?)
        .spawn()
        .with_context(|| {
            format!(
                "Could not start helper program {}",
                command.get_program().to_string_lossy()
            )
        })?;
    let start = Instant::now();
    let status = loop {
        if raster
            .is_some_and(|path| std::fs::metadata(path).is_ok_and(|m| m.len() > MAX_RASTER_BYTES))
        {
            let _ = child.kill();
            let _ = child.wait();
            bail!("Rendered page exceeds the image size limit");
        }
        if stdout.metadata()?.len() > 2 * 1024 * 1024 || stderr.metadata()?.len() > 2 * 1024 * 1024
        {
            let _ = child.kill();
            let _ = child.wait();
            bail!("Helper output exceeded the 2 MiB safety limit");
        }
        if cancel.load(Ordering::Relaxed) || start.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            bail!("Operation cancelled or timed out");
        }
        match child.wait_timeout(Duration::from_millis(50)) {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error.into());
            }
        }
    };
    if !status.success() {
        let error = read_limited(&mut stderr)?;
        bail!("Helper failed: {}", String::from_utf8_lossy(&error).trim());
    }
    read_limited(&mut stdout)
}

#[cfg(target_os = "android")]
pub fn run(_command: &mut Command, _cancel: &AtomicBool, _timeout: Duration) -> Result<Vec<u8>> {
    bail!("PDF/OCR helper execution is unavailable in the Android foundation; an embedded Android PDF/OCR backend is still required")
}

#[cfg(not(target_os = "android"))]
fn read_limited(file: &mut File) -> Result<Vec<u8>> {
    use std::io::{Seek, SeekFrom};
    file.seek(SeekFrom::Start(0))?;
    let mut data = Vec::new();
    file.take(2 * 1024 * 1024).read_to_end(&mut data)?;
    Ok(data)
}

pub fn info(path: &Path, cancel: &AtomicBool) -> Result<PdfInfo> {
    let output = run(
        Command::new("pdfinfo").env("LC_ALL", "C").arg(path),
        cancel,
        Duration::from_secs(30),
    )?;
    parse_info(&String::from_utf8_lossy(&output))
}

pub fn parse_info(output: &str) -> Result<PdfInfo> {
    let mut pages = None;
    let mut author = String::new();
    for line in output.lines() {
        if let Some(value) = line.strip_prefix("Pages:") {
            pages = value.trim().parse::<u32>().ok();
        }
        if let Some(value) = line.strip_prefix("Author:") {
            author = value.trim().to_owned();
        }
        if let Some(value) = line.strip_prefix("Encrypted:") {
            if value.trim().starts_with("yes") {
                bail!("Encrypted PDFs are not supported; import an unencrypted copy");
            }
        }
    }
    let pages = pages
        .filter(|&p| p > 0)
        .context("PDF has no readable pages")?;
    Ok(PdfInfo { pages, author })
}

pub fn render(
    path: &Path,
    page: u32,
    pixels: u32,
    cancel: &AtomicBool,
) -> Result<image::RgbaImage> {
    #[cfg(target_os = "android")]
    {
        let _ = (path, page, pixels, cancel);
        bail!("PDF rendering is unavailable in the Android foundation");
    }
    #[cfg(not(target_os = "android"))]
    render_native(path, page, pixels, cancel)
}

#[cfg(not(target_os = "android"))]
const MAX_RASTER_BYTES: u64 = 80 * 1024 * 1024;

#[cfg(not(target_os = "android"))]
fn render_native(
    path: &Path,
    page: u32,
    pixels: u32,
    cancel: &AtomicBool,
) -> Result<image::RgbaImage> {
    let page = page.checked_add(1).context("Invalid page number")?;
    if cancel.load(Ordering::Relaxed) {
        bail!("Render cancelled");
    }
    let temp = tempfile::tempdir()?;
    let prefix = temp.path().join("page");
    let file = prefix.with_extension("ppm");
    run_with_raster(
        Command::new("pdftoppm")
            .arg("-f")
            .arg(page.to_string())
            .arg("-l")
            .arg(page.to_string())
            .args(["-singlefile", "-scale-to"])
            .arg(pixels.clamp(256, 4096).to_string())
            .arg(path)
            .arg(&prefix),
        cancel,
        Duration::from_secs(30),
        Some(&file),
    )?;
    if std::fs::metadata(&file)?.len() > MAX_RASTER_BYTES {
        bail!("Rendered page exceeds the image size limit");
    }
    let mut data = Vec::new();
    File::open(file)?
        .take(MAX_RASTER_BYTES + 1)
        .read_to_end(&mut data)?;
    if data.len() as u64 > MAX_RASTER_BYTES || cancel.load(Ordering::Relaxed) {
        bail!("Rendered page exceeded limits or was cancelled");
    }
    decode_ppm(&data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ppm_validates_header_dimensions_and_raster() {
        let image = decode_ppm(b"P6\n# generated\n1 1\n255\n\n \xff").unwrap();
        assert_eq!(image.get_pixel(0, 0).0, [10, 32, 255, 255]);
        assert!(decode_ppm(b"P6\r\n1 1\r\n255\r\n\x00\x00\x00").is_ok());
        for invalid in [
            b"P3\n1 1\n255\n0 0 0".as_slice(),
            b"P6\n0 1\n255\n",
            b"P6\n4294967295 2\n255\n",
            b"P6\n4097 1\n255\n",
            b"P6\n1 1\n65535\nabcdef",
            b"P6\n1 1\n255\nab",
            b"P6\n1 1\n255\nabcd",
            b"P6\n1 1\n255",
        ] {
            assert!(decode_ppm(invalid).is_err());
        }
        assert!(decode_ppm(&[b'#'; 2048]).is_err());
    }
}
