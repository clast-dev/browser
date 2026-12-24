use std::io::Cursor;
use std::path::Path;
use std::process::Output;

use clast_browser_engine_fake::FakeEngine;
use clast_browser_sdk::Client;
use clast_browser_service::Service;
use serde_json::{Value, json};
use tokio::process::Command;

use super::workflow::{Browser, fixtures, stdout};

fn reference(snapshot: &str, name: &str) -> String {
    snapshot
        .lines()
        .find(|line| line.contains(name))
        .and_then(|line| line.split_once("[ref="))
        .and_then(|(_, rest)| rest.split_once(']'))
        .unwrap_or_else(|| panic!("no ref for {name} in {snapshot}"))
        .0
        .to_owned()
}

fn value<'a>(text: &'a str, prefix: &str) -> &'a str {
    text.lines()
        .find_map(|line| line.strip_prefix(prefix))
        .unwrap_or_else(|| panic!("missing {prefix:?} in {text}"))
}

fn assert_error(out: Output, code: i32, text: &str) {
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(text),
        "{out:?}"
    );
}

fn decode(path: &Path) -> ((u32, u32), Vec<[u8; 3]>) {
    let data = std::fs::read(path).unwrap();
    let mut image = png::Decoder::new(Cursor::new(data)).read_info().unwrap();
    let mut data = vec![0; image.output_buffer_size().unwrap()];
    let frame = image.next_frame(&mut data).unwrap();
    let pixels = data
        .chunks_exact(frame.color_type.samples())
        .map(|p| [p[0], p[1], p[2]])
        .collect();
    ((frame.width, frame.height), pixels)
}

#[tokio::test]
async fn full_page_capture_includes_the_marker_and_keeps_scroll_and_scale() {
    let (mut browser, base) = (Browser::start().await, fixtures().await);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("capture.png");
    let file = path.to_str().unwrap();
    let tab = browser
        .client
        .open_tab(Some(&format!("{base}/shot.html")))
        .await
        .unwrap();
    let command = |verb| [verb, tab.0.as_str(), file];
    stdout(&browser.run(&["viewport", &tab.0, "320x240@2"], None).await);
    let red = [255, 0, 0];
    stdout(&browser.run(&command("screenshot"), None).await);
    let (size, top) = decode(&path);
    assert_eq!(size, (640, 480));
    assert!(!top.contains(&red));

    let mut full = command("screenshot").to_vec();
    full.push("--full-page");
    stdout(&browser.run(&full, None).await);
    let ((width, height), image) = decode(&path);
    assert_eq!((width, height), (640, 5000));
    assert_eq!(image[(width * 3620 + 100) as usize], red);

    browser
        .client
        .navigate(&tab, &format!("{base}/shot.html#target"))
        .await
        .unwrap();
    stdout(&browser.run(&command("screenshot"), None).await);
    let (_, scrolled) = decode(&path);
    assert!(
        scrolled.contains(&red),
        "the fragment should scroll the marker into view"
    );
    stdout(&browser.run(&full, None).await);
    stdout(&browser.run(&command("screenshot"), None).await);
    assert_eq!(decode(&path).1, scrolled);

    let snapshot = browser.client.snapshot(&tab).await.unwrap();
    let r = reference(&snapshot.content.text, "Target");
    let out = browser
        .run(&["screenshot", &tab.0, file, "--ref", &r], None)
        .await;
    assert!(!value(stdout(&out), "observation: ").is_empty());
    assert_eq!(decode(&path).0, (129, 51));
    assert_eq!(value(stdout(&out), "scale: ").parse::<f64>().unwrap(), 1.0);
    browser.stop().await;
}

#[tokio::test]
async fn trace_and_movie_survive_separate_cli_invocations() {
    let (mut browser, base) = (Browser::start().await, fixtures().await);
    let tab = browser
        .client
        .open_tab(Some(&format!("{base}/longtask.html")))
        .await
        .unwrap();
    let r = reference(
        &browser.client.snapshot(&tab).await.unwrap().content.text,
        "Spin",
    );
    for verb in ["trace", "record"] {
        stdout(&browser.run(&[verb, &tab.0, "start"], None).await);
        assert_error(browser.run(&[verb, &tab.0, "start"], None).await, 1, "Busy");
    }
    stdout(&browser.run(&["click", &tab.0, &r], None).await);
    let trace = browser.run(&["trace", &tab.0, "stop"], None).await;
    let trace = stdout(&trace);
    assert!(
        trace.contains("long task") && trace.contains("<<<untrusted-page-content"),
        "{trace}"
    );
    assert!(trace.contains("deliberateLongTask"), "{trace}");
    let raw = std::fs::read(value(trace, "raw trace: ")).unwrap();
    let raw: Value = serde_json::from_slice(&raw).unwrap();
    assert!(!raw["traceEvents"].as_array().unwrap().is_empty());

    stdout(
        &browser
            .run(
                &["navigate", &tab.0, &format!("{base}/shot.html#target")],
                None,
            )
            .await,
    );
    let record = browser.run(&["record", &tab.0, "stop"], None).await;
    let record = stdout(&record);
    let summary = value(record, "recorded ");
    let (ms, frames) = summary.split_once(" ms, ").unwrap();
    let ms: u32 = ms.parse().unwrap();
    let frames: u32 = frames.trim_end_matches(" frames").parse().unwrap();
    assert!(ms >= 200 && frames > 0, "{record}");
    let movie = Path::new(value(record, "file: "));
    assert_movie(movie, ms, frames);
    browser.stop().await;
}

fn assert_movie(path: &Path, duration_ms: u32, frames: u32) {
    fn child<'a>(mut bytes: &'a [u8], kind: &[u8; 4]) -> &'a [u8] {
        while bytes.len() >= 8 {
            let (size, header) = match u32_at(bytes, 0) as usize {
                1 => (
                    u64::from_be_bytes(bytes[8..16].try_into().unwrap()) as usize,
                    16,
                ),
                n => (n, 8),
            };
            if &bytes[4..8] == kind {
                return &bytes[header..size];
            }
            assert!(size >= header);
            bytes = &bytes[size..];
        }
        panic!("missing {kind:?} atom")
    }
    fn u32_at(bytes: &[u8], offset: usize) -> u32 {
        u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap())
    }
    let data = std::fs::read(path).unwrap();
    let moov = child(&data, b"moov");
    let mvhd = child(moov, b"mvhd");
    assert_eq!(u32_at(mvhd, 12), 1000);
    assert_eq!(u32_at(mvhd, 16), duration_ms);
    let stbl = [b"trak", b"mdia", b"minf", b"stbl"]
        .into_iter()
        .fold(moov, child);
    let (sizes, offsets) = (child(stbl, b"stsz"), child(stbl, b"co64"));
    assert_eq!(u32_at(sizes, 8), frames);
    for i in 0..frames as usize {
        let len = u32_at(sizes, 12 + i * 4) as usize;
        let off = 8 + i * 8;
        let start = u64::from_be_bytes(offsets[off..off + 8].try_into().unwrap()) as usize;
        let jpeg = &data[start..start + len];
        assert!(jpeg.starts_with(&[0xff, 0xd8]) && jpeg.ends_with(&[0xff, 0xd9]));
    }
    if let Ok(probe) = std::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-count_frames",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name,nb_read_frames",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(path)
        .output()
    {
        let text = stdout(&probe);
        assert!(
            probe.stderr.is_empty() && text.contains("codec_name=mjpeg"),
            "{probe:?}"
        );
        assert_eq!(value(text, "nb_read_frames="), frames.to_string());
    }
}

#[tokio::test]
async fn trace_and_record_report_unsupported_and_denied() {
    let state = tempfile::tempdir().unwrap();
    let socket = state.path().join("browser.sock");
    let (service, token) = Service::new(FakeEngine, state.path().to_owned());
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    tokio::spawn(service.serve(listener));
    let mut owner = Client::connect(&socket, &token).await.unwrap();
    let grant = owner.create_workspace().await.unwrap();
    let mut agent = Client::connect(&socket, &grant.token).await.unwrap();
    let tab = agent.open_tab(None).await.unwrap();
    for verb in ["trace", "record"] {
        for action in ["start", "stop"] {
            for (token, error) in [(&grant.token, "Unsupported"), (&token, "Forbidden")] {
                let out = Command::new(env!("CARGO_BIN_EXE_clast-browser"))
                    .args([verb, &tab.0, action])
                    .env_clear()
                    .env("CLAST_BROWSER_STATE_DIR", state.path())
                    .env("CLAST_BROWSER_AUTOSTART", "off")
                    .env("CLAST_BROWSER_TOKEN", token)
                    .output()
                    .await
                    .unwrap();
                assert_error(out, 1, error);
            }
        }
    }
}

#[tokio::test]
async fn screenshot_conflict_is_refused_offline_and_compare_accepts_native_paths() {
    let dir = tempfile::tempdir().unwrap();
    let before = dir.path().join("before.png");
    // macOS refuses to create a file whose name is not UTF-8.
    #[cfg(all(unix, not(target_os = "macos")))]
    let after = {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt as _};
        dir.path().join(OsStr::from_bytes(b"after\xff.png"))
    };
    #[cfg(any(not(unix), target_os = "macos"))]
    let after = dir.path().join("after.png");
    let diff = dir.path().join("diff.png");
    let command = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_clast-browser"));
        cmd.env_clear()
            .env("CLAST_BROWSER_STATE_DIR", dir.path().join("absent"))
            .env("CLAST_BROWSER_AUTOSTART", "off");
        cmd
    };
    let out = command()
        .args(["screenshot", "t1"])
        .arg(&diff)
        .args(["--full-page", "--ref", "e1"])
        .output()
        .await
        .unwrap();
    assert_error(out, 2, "--full-page");
    for flag in ["--full-page", "--ref"] {
        let out = command()
            .args(["screenshot", "t1", flag])
            .output()
            .await
            .unwrap();
        assert_error(out, 2, "usage:");
    }
    let out = command()
        .args(["screenshot", "t1", "./--full-page"])
        .output()
        .await
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    for (path, data) in [(&before, [0, 0]), (&after, [0, 255])] {
        let mut png = png::Encoder::new(std::fs::File::create(path).unwrap(), 2, 1)
            .write_header()
            .unwrap();
        png.write_image_data(&data).unwrap();
        png.finish().unwrap();
    }
    let out = command()
        .arg("compare-screenshots")
        .arg(&before)
        .arg(&after)
        .arg("--diff")
        .arg(&diff)
        .output()
        .await
        .unwrap();
    let text = stdout(&out);
    assert_eq!(value(text, "size: "), "2 1");
    assert_eq!(value(text, "changed: "), "1 2");
    assert_eq!(value(text, "proportion: "), "0.5");
    assert_eq!(value(text, "rectangle: "), "1 0 1 1");
    assert_eq!(decode(&diff).0, (2, 1));
    let missing_parent = dir.path().join("nodir/x.png");
    let out = command()
        .arg("compare-screenshots")
        .arg(&before)
        .arg(&after)
        .arg("--diff")
        .arg(&missing_parent)
        .output()
        .await
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains(&format!("{missing_parent:?}")), "{err}");
    assert!(
        !err.contains(".capture-write-") && !err.contains(".diff-"),
        "{err}"
    );
    assert!(!dir.path().join("absent").exists());
    let control = dir.path().join("missing\u{1b}[2J.png");
    let out = command()
        .arg("compare-screenshots")
        .arg(&before)
        .arg(control)
        .output()
        .await
        .unwrap();
    assert_error(out, 1, r"missing\u{1b}");
}

#[tokio::test]
async fn mcp_saves_pngs_and_compares_them_without_sending_the_inputs() {
    let (mut browser, base) = (Browser::start().await, fixtures().await);
    let tab = browser
        .client
        .open_tab(Some(&format!("{base}/shot.html")))
        .await
        .unwrap();
    stdout(&browser.run(&["viewport", &tab.0, "320x240"], None).await);
    let save = async |browser: &Browser| {
        let result = browser
            .mcp("screenshot", json!({"tab": tab.0, "save": true}))
            .await;
        assert_ne!(result["isError"], true, "{result}");
        let items = result["content"].as_array().unwrap();
        assert!(items.iter().all(|item| item["type"] == "text"), "{result}");
        let text = items
            .iter()
            .filter_map(|item| item["text"].as_str())
            .find(|text| text.starts_with("size: "))
            .unwrap_or_else(|| panic!("no saved capture in {result}"));
        assert_eq!(value(text, "size: "), "320 240");
        let path = value(text, "file: ").to_owned();
        assert!(Path::new(&path).is_file());
        path
    };
    let before = save(&browser).await;
    browser
        .client
        .navigate(&tab, &format!("{base}/shot.html#target"))
        .await
        .unwrap();
    let after = save(&browser).await;
    let result = browser
        .mcp(
            "compare_screenshots",
            json!({"before":before,"after":after}),
        )
        .await;
    assert_ne!(result["isError"], true, "{result}");
    let items = result["content"].as_array().unwrap();
    let diff = items
        .iter()
        .find(|item| item["type"] == "text" && item["text"].as_str().unwrap().contains("changed:"))
        .unwrap();
    let text = diff["text"].as_str().unwrap();
    assert_ne!(value(text, "proportion: "), "0");
    assert!(Path::new(value(text, "file: ")).is_file());
    assert!(
        items.iter().any(|item| item["type"] == "image"),
        "small difference should be inline"
    );
    let equal = browser
        .mcp(
            "compare_screenshots",
            json!({"before":before,"after":before}),
        )
        .await;
    assert_ne!(equal["isError"], true, "{equal}");
    assert!(
        equal["content"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["type"] == "text")
    );
    assert!(equal.to_string().contains("rectangle: none"));
    browser.stop().await;
}
