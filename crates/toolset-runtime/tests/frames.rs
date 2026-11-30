use proto_common::tool_result_frame::Frame;
use proto_common::ToolOutcome;
use shared::scrub::ScrubSet;
use toolset_runtime::parts::frames_for;

const US: char = '\u{1f}';

fn no_scrub() -> ScrubSet {
    ScrubSet::from_env_var("__UNSET_FRAMES_TEST_SCRUB__")
}

fn marker(media_type: &str, path: &str) -> String {
    format!("{US}TOOLSET-IMAGE{US}{media_type}{US}{path}")
}

fn variants(frames: &[proto_common::ToolResultFrame]) -> Vec<&Frame> {
    frames.iter().filter_map(|f| f.frame.as_ref()).collect()
}

fn stdout_text(vars: &[&Frame]) -> String {
    vars.iter()
        .filter_map(|v| match v {
            Frame::Stdout(s) => Some(s.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn stderr_text(vars: &[&Frame]) -> String {
    vars.iter()
        .filter_map(|v| match v {
            Frame::Stderr(s) => Some(s.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn tool_output_streams_as_ordered_typed_frames_ending_in_tool_complete() {
    let root = tempfile::tempdir().unwrap();
    let frames = frames_for(
        "first line\nsecond line\n",
        "a warning\n",
        0,
        &no_scrub(),
        root.path(),
    );
    let vars = variants(&frames);

    let out = stdout_text(&vars);
    assert!(
        out.contains("first line") && out.contains("second line"),
        "stdout lines ride stdout frames, got {out:?}"
    );

    let err = stderr_text(&vars);
    assert!(
        err.contains("a warning"),
        "stderr rides its own stderr frame, got {err:?}"
    );
    assert!(
        !out.contains("a warning"),
        "stderr must be a distinct frame kind, never folded into a stdout frame"
    );

    match vars.last() {
        Some(Frame::Complete(c)) => {
            assert_eq!(
                c.outcome(),
                ToolOutcome::Done,
                "a zero-exit call's terminal is not an error"
            );
            assert_eq!(c.exit_code, 0, "terminal carries the child's exit code");
        }
        other => panic!("the last frame must be the terminal ToolComplete, got {other:?}"),
    }
}

#[test]
fn an_image_marker_becomes_a_toolset_side_image_frame_and_consumes_the_scratch_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shot.png");
    let bytes = vec![0x89u8, 0x50, 0x4e, 0x47, 1, 2, 3];
    std::fs::write(&path, &bytes).unwrap();

    let stdout = format!("{}\n", marker("image/png", path.to_str().unwrap()));
    let frames = frames_for(&stdout, "", 0, &no_scrub(), dir.path());
    let vars = variants(&frames);

    let image = vars.iter().find_map(|v| match v {
        Frame::Image(img) => Some(img),
        _ => None,
    });
    let image = image.expect("a marker line must produce an assembled image frame");
    assert_eq!(
        image.media_type, "image/png",
        "media type carried on the frame"
    );
    assert_eq!(
        image.data, bytes,
        "the assembled image bytes ride the frame"
    );

    assert!(
        !stdout_text(&vars).contains("TOOLSET-IMAGE"),
        "the marker line is consumed into an image frame, not echoed as stdout text"
    );
    assert!(
        !path.exists(),
        "the toolset scratch image is deleted after assembly"
    );
}

#[test]
fn an_image_marker_outside_the_image_root_is_refused_and_leaves_the_file() {
    let base = tempfile::tempdir().unwrap();
    let root = base.path().join("images");
    std::fs::create_dir(&root).unwrap();
    let secret_dir = base.path().join("credentials");
    std::fs::create_dir(&secret_dir).unwrap();
    let secret = secret_dir.join("id_ed25519");
    std::fs::write(&secret, "SECRET-KEY-BYTES").unwrap();
    let sibling = base.path().join("images-x");
    std::fs::create_dir(&sibling).unwrap();
    let sibling_file = sibling.join("shot.png");
    std::fs::write(&sibling_file, "SIBLING-BYTES").unwrap();
    let link = root.join("link.png");
    std::os::unix::fs::symlink(&secret, &link).unwrap();

    let cases = [
        (
            "an absolute path elsewhere",
            secret.to_str().unwrap().to_string(),
        ),
        (
            "a .. path",
            format!("{}/../credentials/id_ed25519", root.display()),
        ),
        (
            "a symlink out of the root",
            link.to_str().unwrap().to_string(),
        ),
        (
            "a sibling-prefix directory",
            sibling_file.to_str().unwrap().to_string(),
        ),
    ];
    for (case, path) in cases {
        let stdout = format!("{}\n", marker("image/png", &path));
        let frames = frames_for(&stdout, "", 0, &no_scrub(), &root);
        let vars = variants(&frames);
        assert!(
            !vars.iter().any(|v| matches!(v, Frame::Image(_))),
            "{case}: no image frame"
        );
        assert!(
            stdout_text(&vars).contains("image result unavailable"),
            "{case}: an unavailable-image text frame, got {:?}",
            stdout_text(&vars)
        );
    }
    assert_eq!(
        std::fs::read_to_string(&secret).unwrap(),
        "SECRET-KEY-BYTES"
    );
    assert_eq!(
        std::fs::read_to_string(&sibling_file).unwrap(),
        "SIBLING-BYTES"
    );
}

#[test]
fn an_image_marker_naming_a_pipe_is_refused_without_blocking() {
    let root = tempfile::tempdir().unwrap();
    let pipe = root.path().join("pipe.png");
    let made = std::process::Command::new("mkfifo")
        .arg(&pipe)
        .status()
        .unwrap();
    assert!(made.success(), "test setup: mkfifo");

    let stdout = format!("{}\n", marker("image/png", pipe.to_str().unwrap()));
    let root_path = root.path().to_path_buf();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(frames_for(&stdout, "", 0, &no_scrub(), &root_path));
    });
    let frames = match rx.recv_timeout(std::time::Duration::from_secs(5)) {
        Ok(frames) => frames,
        Err(_) => {
            let _ = std::fs::OpenOptions::new().write(true).open(&pipe);
            panic!("the runtime blocked reading a named pipe");
        }
    };
    let vars = variants(&frames);
    assert!(!vars.iter().any(|v| matches!(v, Frame::Image(_))));
    assert!(stdout_text(&vars).contains("image result unavailable"));
}

#[test]
fn stdout_and_stderr_frames_are_scrubbed_before_leaving_the_toolset() {
    let scrub = ScrubSet::from_secrets(&[("Tok", "hunter2-secret-token")]);
    assert!(
        !scrub.is_empty(),
        "test setup: the scrub set must be armed with the secret"
    );

    let root = tempfile::tempdir().unwrap();
    let frames = frames_for(
        "stdout mentions hunter2-secret-token here\n",
        "stderr mentions hunter2-secret-token too\n",
        0,
        &scrub,
        root.path(),
    );

    let vars = variants(&frames);
    for v in &vars {
        if let Frame::Stdout(s) | Frame::Stderr(s) = v {
            assert!(
                !s.contains("hunter2-secret-token"),
                "every text frame must be scrubbed; secret leaked in {s:?}"
            );
        }
    }
    let joined = format!("{}|{}", stdout_text(&vars), stderr_text(&vars));
    assert!(
        joined.contains("[REDACTED:Tok]"),
        "scrubbed frames carry the redaction tag (proves scrub ran, not that lines were dropped), got {joined:?}"
    );
}
