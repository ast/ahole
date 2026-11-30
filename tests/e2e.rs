//! End-to-end tests that drive the real binary.
//!
//! Both sides run with `--relay none`, so nothing leaves the machine: the
//! ticket carries direct addresses and the two endpoints dial each other over
//! loopback. That also exercises the path where there is no relay to wait for.

use std::{
    io::{BufRead, BufReader},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

fn ahole() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ahole"));
    cmd.args(["--relay", "none", "--no-progress"]);
    cmd
}

/// Starts a sender and reads the ticket off its stdout. The sender keeps
/// running until someone fetches from it.
///
/// A thread goes on draining stdout until the sender exits. It has to: closing
/// the pipe early would kill the sender with a broken pipe the next time it
/// printed anything.
fn start_send(path: &Path) -> (Child, String) {
    let mut child = ahole()
        .arg("send")
        .arg(path)
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawning the sender");
    let stdout = child.stdout.take().expect("piped stdout");
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut tx = Some(tx);
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if let Some(ticket) = line.strip_prefix("ahole recv ")
                && let Some(tx) = tx.take()
            {
                let _ = tx.send(ticket.to_string());
            }
        }
    });
    match rx.recv_timeout(Duration::from_secs(30)) {
        Ok(ticket) => (child, ticket),
        Err(_) => {
            let _ = child.kill();
            panic!("the sender printed no ticket within 30s");
        }
    }
}

fn recv(ticket: &str, to: &Path) {
    let out = ahole()
        .args(["recv", ticket])
        .arg("--to")
        .arg(to)
        .output()
        .expect("running the receiver");
    assert!(
        out.status.success(),
        "receive failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn a_directory_makes_the_round_trip() {
    let src = tempfile::tempdir().unwrap();
    let holiday = src.path().join("holiday");
    std::fs::create_dir_all(holiday.join("raw")).unwrap();
    std::fs::write(holiday.join("notes.txt"), b"we went to the sea").unwrap();
    // Big enough to need more than one chunk, so the transfer is not trivial.
    let photo = vec![7u8; 300 * 1024];
    std::fs::write(holiday.join("raw/IMG_1.jpg"), &photo).unwrap();

    let (mut sender, ticket) = start_send(&holiday);
    let dest = tempfile::tempdir().unwrap();
    recv(&ticket, dest.path());

    assert_eq!(
        std::fs::read(dest.path().join("holiday/notes.txt")).unwrap(),
        b"we went to the sea"
    );
    assert_eq!(
        std::fs::read(dest.path().join("holiday/raw/IMG_1.jpg")).unwrap(),
        photo
    );

    // The whole point of the provider-event bookkeeping: the sender notices it
    // is finished and stops on its own.
    let status = sender.wait().expect("waiting for the sender");
    assert!(status.success(), "the sender should exit cleanly");

    // Neither side may leave its scratch store behind. The sender keeps its
    // one beside what it sends, not inside it.
    assert!(!has_scratch(src.path()), "sender left a scratch directory");
    assert!(
        !has_scratch(dest.path()),
        "receiver left a scratch directory"
    );
}

#[test]
fn a_single_file_keeps_its_name() {
    let src = tempfile::tempdir().unwrap();
    let file = src.path().join("report.pdf");
    std::fs::write(&file, b"%PDF-1.4 not really").unwrap();

    let (mut sender, ticket) = start_send(&file);
    let dest = tempfile::tempdir().unwrap();
    recv(&ticket, dest.path());

    assert_eq!(
        std::fs::read(dest.path().join("report.pdf")).unwrap(),
        b"%PDF-1.4 not really"
    );
    assert!(sender.wait().unwrap().success());
}

#[test]
fn an_existing_file_is_not_clobbered_without_asking() {
    let src = tempfile::tempdir().unwrap();
    let file = src.path().join("notes.txt");
    // Smaller than one chunk on purpose: a receiver's size probe asks for the
    // last chunk of every file, and for a file this small that probe hands over
    // the whole thing. The sender must not take that for a finished transfer
    // and quit before the second attempt below.
    let contents = b"notes worth keeping";
    std::fs::write(&file, contents).unwrap();

    let (mut sender, ticket) = start_send(&file);
    let dest = tempfile::tempdir().unwrap();
    std::fs::write(dest.path().join("notes.txt"), b"precious").unwrap();

    let out = ahole()
        .args(["recv", &ticket])
        .arg("--to")
        .arg(dest.path())
        .output()
        .unwrap();
    assert!(!out.status.success(), "receiving should have refused");
    assert_eq!(
        std::fs::read(dest.path().join("notes.txt")).unwrap(),
        b"precious",
        "the existing file must be untouched"
    );

    // ... and it goes through once we say so.
    let out = ahole()
        .args(["recv", &ticket, "--overwrite"])
        .arg("--to")
        .arg(dest.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "overwriting receive failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read(dest.path().join("notes.txt")).unwrap(),
        contents
    );

    assert!(sender.wait().unwrap().success());
}

/// `--ticket-only` is for scripts: stdout carries the ticket and nothing else.
#[test]
fn ticket_only_prints_just_the_ticket() {
    let src = tempfile::tempdir().unwrap();
    let file = src.path().join("report.pdf");
    std::fs::write(&file, b"%PDF-1.4 not really").unwrap();

    let mut sender = ahole()
        .args(["send", "--ticket-only"])
        .arg(&file)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawning the sender");
    let mut stdout = BufReader::new(sender.stdout.take().expect("piped stdout"));
    let mut ticket = String::new();
    stdout.read_line(&mut ticket).expect("reading the ticket");

    let dest = tempfile::tempdir().unwrap();
    recv(ticket.trim_end(), dest.path());
    assert!(dest.path().join("report.pdf").is_file());

    let mut rest = String::new();
    std::io::Read::read_to_string(&mut stdout, &mut rest).unwrap();
    assert_eq!(rest, "", "nothing but the ticket belongs on stdout");
    let out = sender.wait_with_output().expect("waiting for the sender");
    assert!(out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("sent "),
        "the summary should have moved to stderr"
    );
}

/// Files are served from where they are, so one that is deleted leaves the
/// sender with nothing to give. It has to say so and stop, not wait for ever.
#[test]
fn a_sender_stops_when_its_file_is_deleted() {
    let src = tempfile::tempdir().unwrap();
    let file = src.path().join("report.pdf");
    std::fs::write(&file, vec![7u8; 300 * 1024]).unwrap();

    let mut sender = ahole()
        .args(["send", "--ticket-only"])
        .arg(&file)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawning the sender");
    let mut stdout = BufReader::new(sender.stdout.take().expect("piped stdout"));
    let mut ticket = String::new();
    stdout.read_line(&mut ticket).expect("reading the ticket");
    assert!(!ticket.trim().is_empty(), "the sender printed no ticket");

    std::fs::remove_file(&file).unwrap();
    let out = sender.wait_with_output().expect("waiting for the sender");
    assert!(!out.status.success(), "the sender should report a failure");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("report.pdf changed or was deleted"),
        "the sender should name the file: {stderr}"
    );
    assert!(!has_scratch(src.path()), "sender left a scratch directory");
}

/// A killed sender cannot clean up after itself, so the next one to run in
/// the same place does it.
#[cfg(unix)]
#[test]
fn the_next_send_removes_what_a_killed_one_left() {
    let src = tempfile::tempdir().unwrap();
    let file = src.path().join("notes.txt");
    std::fs::write(&file, b"notes worth keeping").unwrap();

    let (mut killed, _ticket) = start_send(&file);
    killed.kill().expect("killing the sender");
    killed.wait().expect("waiting for the killed sender");
    assert_eq!(
        scratch_count(src.path()),
        1,
        "a kill should leave its store"
    );

    let (mut sender, _ticket) = start_send(&file);
    assert_eq!(
        scratch_count(src.path()),
        1,
        "only the running sender's store should be there"
    );
    let status = Command::new("kill")
        .args(["-TERM", &sender.id().to_string()])
        .status()
        .expect("running kill");
    assert!(status.success());
    sender.wait().expect("waiting for the sender");
    assert_eq!(scratch_count(src.path()), 0);
}

/// The same on the receiving side: a store left in the target directory by a
/// killed receive is gone after the next receive there.
#[test]
fn a_receive_removes_a_leftover_store() {
    let src = tempfile::tempdir().unwrap();
    let file = src.path().join("report.pdf");
    std::fs::write(&file, b"%PDF-1.4 not really").unwrap();

    let dest = tempfile::tempdir().unwrap();
    let leftover = dest.path().join(".ahole-recv-leftover");
    std::fs::create_dir(&leftover).unwrap();
    std::fs::write(leftover.join("lock"), b"").unwrap();

    let (mut sender, ticket) = start_send(&file);
    recv(&ticket, dest.path());
    assert!(dest.path().join("report.pdf").is_file());
    assert!(
        !has_scratch(dest.path()),
        "the leftover store is still there"
    );
    assert!(sender.wait().unwrap().success());
}

/// A signal while the sender is still importing has to clean up like any other
/// way out: that is the slow part, and so the likeliest moment for a ctrl-c.
#[cfg(unix)]
#[test]
fn an_interrupted_import_leaves_no_scratch() {
    let src = tempfile::tempdir().unwrap();
    let file = src.path().join("huge.bin");
    // Sparse, so it costs no disk, but hashing it still takes seconds.
    std::fs::File::create(&file)
        .unwrap()
        .set_len(8 * 1024 * 1024 * 1024)
        .unwrap();

    let sender = ahole()
        .arg("send")
        .arg(&file)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawning the sender");
    // The scratch store appearing means the import is about to start.
    for _ in 0..3000 {
        if has_scratch(src.path()) {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(has_scratch(src.path()), "the sender never got going");

    let status = Command::new("kill")
        .args(["-TERM", &sender.id().to_string()])
        .status()
        .expect("running kill");
    assert!(status.success());
    let out = sender.wait_with_output().expect("waiting for the sender");

    // No ticket on stdout: the signal arrived during the import, not after it.
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("ahole recv "),
        "the import finished before the signal: {stdout}"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("interrupted"),
        "the sender should say it was interrupted"
    );
    assert!(
        !has_scratch(src.path()),
        "the interrupted sender left a scratch directory"
    );
}

/// True if the directory holds one of our `.ahole-*` scratch stores.
fn has_scratch(dir: &Path) -> bool {
    scratch_count(dir) > 0
}

fn scratch_count(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with(".ahole-"))
        .count()
}
