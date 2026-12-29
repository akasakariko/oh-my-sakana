//! The writer uses the same actual nonblocking pipe semantics as a redirected
//! CLI. A missing optional event may not corrupt the following terminal JSONL.
use super::*;
use std::os::fd::AsRawFd as _;

fn synthetic_pipe() -> (File, ReportOutput, usize) {
    let mut pair = [-1; 2];
    // SAFETY: a two-element out buffer; on success, each fresh fd is owned
    // exactly once, and flags apply only to this private test pipe.
    assert_eq!(
        unsafe { libc::pipe2(pair.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) },
        0
    );
    let (reader, writer) = unsafe {
        (
            File::from(OwnedFd::from_raw_fd(pair[0])),
            File::from(OwnedFd::from_raw_fd(pair[1])),
        )
    };
    // SAFETY: query the immutable capacity of our live, locally owned pipe.
    let capacity = unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_GETPIPE_SZ) };
    assert!((1..=2 * 1024 * 1024).contains(&capacity));
    (
        reader,
        ReportOutput {
            file: writer,
            json: true,
            stop_new_reports: None,
        },
        usize::try_from(capacity).unwrap(),
    )
}

#[tokio::test]
async fn cancel_preserves_partial_json_record_skips_new_progress_and_delivers_terminal_line() {
    check_partial_json_record(false).await;
}

#[tokio::test]
async fn second_interrupt_finishes_the_started_json_record_but_skips_the_next() {
    check_partial_json_record(true).await;
}

async fn check_partial_json_record(second_interrupt: bool) {
    let (mut reader, mut output, capacity) = synthetic_pipe();
    let (sender, stop) = watch::channel(false);
    let (urgent, receiver) = watch::channel(false);
    output.stop_new_reports = Some(receiver);
    let first = format!(
        "{}\n",
        json!({"type":"progress","large":"a".repeat(capacity+4096)})
    );
    let last = "{\"type\":\"finished\",\"usage\":5}\n";
    let expected = if second_interrupt {
        first.as_bytes().to_vec()
    } else {
        [first.as_bytes(), last.as_bytes()].concat()
    };
    let write = async {
        output.write(&first, &stop, false).await.unwrap();
        output
            .write("{\"type\":\"optional-after-stop\"}\n", &stop, false)
            .await
            .unwrap();
        output.write(last, &stop, true).await.unwrap();
        drop(output);
    };
    let read = async {
        let mut bytes = Vec::new();
        let mut buffer = [0; 4096];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(size) => {
                    if bytes.is_empty() {
                        assert!(size < first.len());
                        sender.send_replace(true);
                        if second_interrupt {
                            urgent.send_replace(true);
                        }
                    }
                    bytes.extend_from_slice(&buffer[..size]);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                Err(e) => panic!("reading synthetic JSON pipe: {e}"),
            }
        }
        bytes
    };
    let (_, actual) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(write, read) })
            .await
            .unwrap();
    assert_eq!(actual, expected);
}
#[tokio::test]
async fn real_broken_sink_still_errors_for_terminal_report_after_cancel() {
    let (reader, mut output, _) = synthetic_pipe();
    drop(reader);
    let (_sender, stop) = watch::channel(true);
    let failure = output
        .write("{\"type\":\"finished\"}\n", &stop, true)
        .await
        .unwrap_err();
    assert_eq!(
        failure.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::BrokenPipe
    );
}
