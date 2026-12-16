use super::*;

fn generated_score(path: &Path, scanned: bool) {
    let mut stream = Vec::new();
    if scanned {
        stream.extend_from_slice(b"q 612 0 0 792 0 0 cm /Scan Do Q\n");
    } else {
        stream.extend_from_slice(b"0.1 0.2 0.3 RG 0.6 w\n");
        for staff in 0..12 {
            for line in 0..5 {
                let y = 720 - staff * 54 - line * 5;
                stream.extend_from_slice(format!("40 {y} m 572 {y} l S\n").as_bytes());
            }
            for note in 0..24 {
                let x = 55 + note * 21;
                let y = 710 - staff * 54 + (note % 5) * 3;
                stream.extend_from_slice(
                    format!(
                        "{x} {y} 4 3 re f {} {y} m {} {} l S\n",
                        x + 4,
                        x + 4,
                        y + 20
                    )
                    .as_bytes(),
                );
            }
        }
    }
    let mut objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << {} >> >>",
            if scanned { "/XObject << /Scan 5 0 R >>" } else { "" },
        ).into_bytes(),
        [format!("<< /Length {} >>\nstream\n", stream.len()).into_bytes(), stream, b"\nendstream".to_vec()].concat(),
    ];
    if scanned {
        let mut image = image::RgbImage::new(1224, 1584);
        for (x, y, pixel) in image.enumerate_pixels_mut() {
            let noise = ((x.wrapping_mul(1664525) ^ y.wrapping_mul(1013904223)) % 13) as u8;
            let staff = (144..1440).contains(&y)
                && (y - 144) % 108 < 42
                && (y - 144) % 10 < 2
                && (80..1144).contains(&x);
            let note = (x % 42 < 8) && (y % 108 < 7);
            let shade = if staff || note {
                20 + noise
            } else {
                242 + noise
            };
            *pixel = image::Rgb([shade, shade, shade]);
        }
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90)
            .encode_image(&image)
            .unwrap();
        objects.push([
            format!("<< /Type /XObject /Subtype /Image /Width 1224 /Height 1584 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /DCTDecode /Length {} >>\nstream\n", jpeg.len()).into_bytes(),
            jpeg, b"\nendstream".to_vec(),
        ].concat());
    }
    let mut data = b"%PDF-1.4\n".to_vec();
    let mut offsets = vec![0];
    for (i, object) in objects.iter().enumerate() {
        offsets.push(data.len());
        data.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        data.extend_from_slice(object);
        data.extend_from_slice(b"\nendobj\n");
    }
    let xref = data.len();
    data.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len()).as_bytes());
    for offset in &offsets[1..] {
        data.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    data.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            offsets.len(),
        )
        .as_bytes(),
    );
    fs::write(path, data).unwrap();
}

fn legacy_png(path: &Path, pixels: u32) -> image::RgbaImage {
    let temp = tempfile::tempdir().unwrap();
    let prefix = temp.path().join("legacy");
    pdf::run(
        std::process::Command::new("pdftoppm")
            .args(["-f", "1", "-l", "1", "-singlefile", "-scale-to"])
            .arg(pixels.to_string())
            .arg("-png")
            .arg(path)
            .arg(&prefix),
        &AtomicBool::new(false),
        Duration::from_secs(30),
    )
    .unwrap();
    image::open(prefix.with_extension("png"))
        .unwrap()
        .into_rgba8()
}

#[test]
fn raw_pdf_raster_matches_png_for_generated_vector_and_scan() {
    let temp = tempfile::tempdir().unwrap();
    for scanned in [false, true] {
        let path = temp.path().join(format!("generated-{scanned}.pdf"));
        generated_score(&path, scanned);
        let raw = pdf::render(&path, 0, 512, &AtomicBool::new(false)).unwrap();
        let png = legacy_png(&path, 512);
        assert_eq!(raw, png, "Raster color/background/antialiasing changed");
    }
}

#[test]
fn rapid_viewport_changes_and_full_result_queue_shutdown_remain_safe() {
    let (temp, paths) = setup();
    let source = temp.path().join("rapid.pdf");
    make_pdf(&source, 20, "Generated rapid navigation");
    let db = Library::open(&paths).unwrap();
    import_file(&source, &paths, &db, &AtomicBool::new(false)).unwrap();
    let hash = db.scores().unwrap()[0].hash.clone();
    let ctx = eframe::egui::Context::default();
    let mut renderer = PageRenderer::new(paths, ctx.clone());
    let key = |page| PageKey {
        hash: hash.clone(),
        page,
        pixels: 512,
    };
    for page in [0, 7, 2, 18, 0, 19, 5, 4] {
        renderer.set_view(&[key(page)], &[]);
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while renderer.texture(&key(4)).is_none() {
        renderer.poll(&ctx);
        assert!(renderer.failure(&key(4)).is_none());
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    for page in 5..13 {
        renderer.request(key(page));
    }
    // Let the worker fill its bounded channel; Drop must disconnect before join.
    std::thread::sleep(Duration::from_millis(500));
    let start = Instant::now();
    drop(renderer);
    assert!(start.elapsed() < Duration::from_secs(2));
}

/// Run with cargo test --release --test core rendering_performance -- --ignored --nocapture.
#[test]
#[ignore = "opt-in generated-fixture performance measurement"]
fn rendering_performance() {
    let (temp, paths) = setup();
    for scanned in [false, true] {
        let path = temp.path().join(format!("benchmark-{scanned}.pdf"));
        generated_score(&path, scanned);
        for pixels in [1536, 2560] {
            let mut raw = Vec::new();
            let mut png = Vec::new();
            for _ in 0..5 {
                let start = Instant::now();
                let raw_image = pdf::render(&path, 0, pixels, &AtomicBool::new(false)).unwrap();
                raw.push(start.elapsed());
                let start = Instant::now();
                let png_image = legacy_png(&path, pixels);
                png.push(start.elapsed());
                assert_eq!(raw_image, png_image);
            }
            raw.sort();
            png.sort();
            println!(
                "generated {} {pixels}px helper+decode median: PNG {:.2}ms, raw {:.2}ms",
                if scanned { "scan-like" } else { "vector" },
                png[2].as_secs_f64() * 1000.0,
                raw[2].as_secs_f64() * 1000.0
            );
        }
    }
    let source = temp.path().join("page-turns.pdf");
    make_pdf(&source, 6, "Generated page turns");
    let db = Library::open(&paths).unwrap();
    import_file(&source, &paths, &db, &AtomicBool::new(false)).unwrap();
    let hash = db.scores().unwrap()[0].hash.clone();
    let key = |page| PageKey {
        hash: hash.clone(),
        page,
        pixels: 2560,
    };
    let ctx = eframe::egui::Context::default();
    let mut renderer = PageRenderer::new(paths, ctx.clone());
    let started = Instant::now();
    let mut preview = None;
    renderer.set_view(&[key(0)], &[key(1), key(2)]);
    let deadline = started + Duration::from_secs(20);
    while renderer.ready_count(&[key(0), key(1), key(2)]) < 3 {
        renderer.poll(&ctx);
        if preview.is_none() && renderer.best_texture(&key(0)).is_some() {
            preview = Some(started.elapsed());
        }
        renderer.set_view(&[key(0)], &[key(1), key(2)]);
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    let turn = Instant::now();
    renderer.set_view(&[key(1)], &[key(2), key(0)]);
    assert!(renderer.best_texture(&key(1)).is_some());
    println!("headless renderer cold preview: {:.2}ms; warm turn lookup+scheduling: {:.3}ms; cache {:?}; stats {:?}",
        preview.unwrap().as_secs_f64() * 1000.0, turn.elapsed().as_secs_f64() * 1000.0,
        renderer.cache_usage(), renderer.stats());
}
