use super::*;
use std::os::unix::net::UnixStream;

fn transfer_pair() -> (File, File) {
    let (read, write) = UnixStream::pair().unwrap();
    (File::from(OwnedFd::from(read)), File::from(OwnedFd::from(write)))
}

#[test]
fn reads_up_to_the_cap_and_refuses_more() {
    for length in [100, 101] {
        let (read, mut write) = transfer_pair();
        write.write_all(&vec![7; length]).unwrap();
        drop(write);
        let result = read_with_timeout(read, 100);
        if length == 100 {
            assert_eq!(result.unwrap(), vec![7; 100]);
        } else {
            assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidData);
        }
    }
}

#[test]
fn a_slow_trickle_still_ends_at_the_deadline() {
    let (read, mut write) = transfer_pair();
    let writer = std::thread::spawn(move || {
        for _ in 0..40 {
            if write.write_all(b"x").is_err() {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    });
    let start = Instant::now();
    let error = read_within(read, 1 << 20, Duration::from_millis(300)).unwrap_err();
    assert!(start.elapsed() < Duration::from_millis(850));
    assert_eq!(error.kind(), ErrorKind::TimedOut);
    writer.join().unwrap();
}

#[test]
fn an_expired_send_ceiling_takes_precedence_over_a_writable_pipe() {
    let (mut read, write) = transfer_pair();
    let error =
        write_with_deadlines(write, b"ready", SEND_IDLE_TIMEOUT, Duration::ZERO).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::TimedOut);
    let mut received = Vec::new();
    read.read_to_end(&mut received).unwrap();
    assert!(received.is_empty());
}

#[test]
fn a_fifth_send_is_refused_until_a_permit_is_released() {
    let active = Arc::new(AtomicUsize::new(0));
    let mut permits: Vec<_> =
        (0..MAX_ACTIVE_SENDS).map(|_| SendPermit::acquire(&active).unwrap()).collect();
    assert!(SendPermit::acquire(&active).is_none());
    drop(permits.pop());
    permits.push(SendPermit::acquire(&active).unwrap());
    assert!(SendPermit::acquire(&active).is_none());
    drop(permits);
    assert_eq!(active.load(Ordering::Relaxed), 0);
}

#[test]
fn owned_primary_text_respects_the_cap_and_lost_ownership() {
    assert_eq!(primary_owned_text(Some("é"), 2).unwrap(), "é");
    assert_eq!(primary_owned_text(Some("é"), 1).unwrap_err().kind(), ErrorKind::InvalidData);
    assert_eq!(primary_owned_text(None, 2).unwrap_err().kind(), ErrorKind::NotFound);
}

#[test]
fn a_peer_that_keeps_the_pipe_open_without_reading_cannot_block_a_send() {
    let (_read, write) = transfer_pair();
    let bytes = vec![7; 2 << 20];
    let error = write_with_deadlines(write, &bytes, Duration::from_millis(50), SEND_TOTAL_TIMEOUT)
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::TimedOut);
}

#[test]
fn a_slow_reader_receives_the_whole_selection_while_the_send_keeps_moving() {
    let (mut read, write) = transfer_pair();
    let text = vec![b'x'; 4 << 20];
    let reader = std::thread::spawn(move || -> io::Result<Vec<u8>> {
        let mut received = Vec::new();
        let mut chunk = [0; 64 << 10];
        loop {
            std::thread::sleep(Duration::from_millis(20));
            let count = read.read(&mut chunk)?;
            if count == 0 {
                return Ok(received);
            }
            received.extend_from_slice(&chunk[..count]);
        }
    });
    let idle_limit = Duration::from_millis(500);
    let start = Instant::now();
    let result = write_with_deadlines(write, &text, idle_limit, SEND_TOTAL_TIMEOUT);
    let received = reader.join().unwrap().unwrap();

    assert!(start.elapsed() > idle_limit);
    result.unwrap();
    assert_eq!(received, text);
}

#[test]
fn a_reader_making_progress_still_hits_the_total_send_ceiling() {
    let (mut read, write) = transfer_pair();
    let reader = std::thread::spawn(move || {
        let mut received = 0;
        let mut chunk = [0; 8192];
        loop {
            let count = read.read(&mut chunk).unwrap();
            if count == 0 {
                return received;
            }
            received += count;
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    let text = vec![b'x'; 4 << 20];
    let start = Instant::now();
    let error =
        write_with_deadlines(write, &text, Duration::from_secs(2), Duration::from_millis(250))
            .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::TimedOut);
    assert!(start.elapsed() < Duration::from_secs(2));
    let received = reader.join().unwrap();
    assert!(received > 0 && received < text.len());
}

#[test]
fn a_primary_offer_matches_its_source_across_seats() {
    let selections = [("local;primary=1", "first"), ("local;primary=2", "second")];
    let offer = |marker: &str| [marker.to_owned(), "text/plain".to_owned()];
    let read = |marker: &str, cap| {
        primary_offer_text(&offer(marker), "local", selections.into_iter(), cap)
    };
    assert_eq!(read("local;primary=2", 6).unwrap().unwrap(), "second");
    assert_eq!(read("local;primary=2", 5).unwrap().unwrap_err().kind(), ErrorKind::InvalidData);
    assert_eq!(read("local;primary=3", 32).unwrap().unwrap_err().kind(), ErrorKind::NotFound);
    assert!(read("another;primary=2", 32).is_none());
}
