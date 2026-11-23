//! A drain deadline must distinguish delayed readers from a live pipe writer.
#![allow(clippy::expect_used)]

use super::*;
use std::process::Stdio;

fn piped_child(command: &str) -> Child {
    Command::new("/bin/sh")
        .args(["-c", command])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("owned pipe fixture")
}

async fn assert_pipe_writers_closed(
    closure: &OutputPipeClosure,
    captured: &mpsc::Receiver<Captured>,
) {
    // Reaping the child does not synchronize pipe readiness on every platform.
    // Keep the readers pending: only observed hangups on both pipes may finish
    // this wait, and probing must leave their buffered bytes untouched.
    assert!(!captured.is_closed(), "the readers have not delivered EOF");
    tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        while !closure.can_finish_drain(captured) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("both pipe hangups must become observable before the deadline");
}

#[tokio::test]
async fn pipe_drain_deadline_preserves_eof_and_bytes_before_readers_run() {
    let mut child = piped_child("printf stdout; printf stderr >&2");
    let mut stdout = child.stdout.take().expect("stdout");
    let mut stderr = child.stderr.take().expect("stderr");
    let closure = OutputPipeClosure::capture(&stdout, &stderr);
    let (_pending_reader, captured) = mpsc::channel(1);
    child.wait().await.expect("writer exits");
    assert!(!captured.is_closed(), "the reader has not delivered EOF");
    assert_pipe_writers_closed(&closure, &captured).await;
    // The hangup witness must not consume the buffered final output.
    let mut out = Vec::new();
    let mut err = Vec::new();
    stdout.read_to_end(&mut out).await.expect("stdout EOF");
    stderr.read_to_end(&mut err).await.expect("stderr EOF");
    assert_eq!(out, b"stdout");
    assert_eq!(err, b"stderr");
}

#[tokio::test]
async fn pipe_drain_deadline_retains_a_live_writer_on_either_stream() {
    for (command, has_stdout, has_stderr) in [
        ("printf o; printf e >&2; read line; exit 0", true, true),
        ("exec 1>&-; printf e >&2; read line; exit 0", false, true),
        ("exec 2>&-; printf o; read line; exit 0", true, false),
    ] {
        let mut child = piped_child(command);
        let mut stdout = child.stdout.take().expect("stdout");
        let mut stderr = child.stderr.take().expect("stderr");
        let closure = OutputPipeClosure::capture(&stdout, &stderr);
        let (_pending_reader, captured) = mpsc::channel(1);
        let mut byte = [0];
        if has_stdout {
            stdout.read_exact(&mut byte).await.expect("writer ready");
            assert_eq!(byte, *b"o");
        }
        if has_stderr {
            stderr.read_exact(&mut byte).await.expect("writer ready");
            assert_eq!(byte, *b"e");
        }
        assert!(
            !closure.can_finish_drain(&captured),
            "one or both live writers must retain the bounded drain fault"
        );
        child.stdin.take();
        child.wait().await.expect("release owned writer");
        assert_pipe_writers_closed(&closure, &captured).await;
        let mut out = Vec::new();
        let mut err = Vec::new();
        stdout.read_to_end(&mut out).await.expect("stdout EOF");
        stderr.read_to_end(&mut err).await.expect("stderr EOF");
        assert!(out.is_empty(), "stdout had only its exact ready byte");
        assert!(err.is_empty(), "stderr had only its exact ready byte");
    }
}

#[tokio::test]
async fn pipe_drain_uncertainty_never_confirms_pending_output() {
    let closure = OutputPipeClosure { descriptors: None };
    let (sender, mut captured) = mpsc::channel(1);
    assert!(
        !closure.can_finish_drain(&captured),
        "unavailable pipe inspection is not a closure witness"
    );
    sender
        .send(Captured::Chunk(OutputStream::Stdout, b"last".to_vec()))
        .await
        .expect("buffered final chunk");
    drop(sender);
    assert!(
        closure.can_finish_drain(&captured),
        "finished readers leave a finite backlog even when pipe inspection is unavailable"
    );
    match captured.recv().await.expect("retained final chunk") {
        Captured::Chunk(OutputStream::Stdout, bytes) => assert_eq!(bytes, b"last"),
        other => panic!("wrong final output: {other:?}"),
    }
    assert!(captured.recv().await.is_none());
}
