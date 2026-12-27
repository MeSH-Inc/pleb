//! Private file publication, never a stdout path. The reader's only variable
//! is how many body bytes it buffers at once.
use crate::common::{MockHttpResponse, MockHttpServer, TempStateDir};
use pleb::daemon::{daemon_http_get_with_executable, daemon_stop, DaemonTarget};
use ring::digest::{Context, SHA256};
use serde_json::{json, Value};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

const CHUNK: usize = 64 * 1024;
const LIMIT: usize = 32 * 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(10);

fn receive(mut stream: UnixStream, dir: &TempStateDir, buffered: bool) -> io::Result<usize> {
    let mut length = [0; 4];
    stream.read_exact(&mut length)?;
    let mut remaining = u32::from_be_bytes(length) as usize;
    if remaining > LIMIT {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let cap = if buffered {
        remaining
    } else {
        remaining.min(CHUNK)
    };
    let mut buffer = vec![0; cap];
    let staged = dir.join("reply.part");
    let mut file = OpenOptions::new()
        .mode(0o600)
        .create_new(true)
        .write(true)
        .open(&staged)?;
    let result = (|| {
        while remaining > 0 {
            let take = remaining.min(cap);
            stream.read_exact(&mut buffer[..take])?;
            file.write_all(&buffer[..take])?;
            remaining -= take;
        }
        file.sync_all()?;
        fs::rename(&staged, dir.join("reply"))?;
        File::open(dir.path())?.sync_all()?;
        Ok(cap)
    })();
    if result.is_err() && staged.exists() {
        fs::remove_file(staged)?;
    }
    result
}

pub(crate) fn trial(buffered: bool, size: usize, sent: usize) -> Value {
    let state = TempStateDir::new();
    let (mut tx, rx) = UnixStream::pair().unwrap();
    tx.set_write_timeout(Some(DEADLINE)).unwrap();
    rx.set_read_timeout(Some(DEADLINE)).unwrap();
    let now = Instant::now();
    let (result, expected) = std::thread::scope(|scope| {
        let writer = scope.spawn(move || {
            let mut digest = Context::new(&SHA256);
            tx.write_all(&(size as u32).to_be_bytes()).unwrap();
            let mut offset = 0;
            while offset < sent {
                let mut bytes = [0u8; CHUNK];
                bytes.fill((offset / CHUNK % 251) as u8);
                let chunk = &bytes[..CHUNK.min(sent - offset)];
                tx.write_all(chunk).unwrap();
                digest.update(chunk);
                offset += chunk.len();
            }
            digest.finish()
        });
        (receive(rx, &state, buffered), writer.join().unwrap())
    });
    let elapsed = now.elapsed().as_micros();
    let published = state.join("reply");
    assert!(!state.join("reply.part").exists());
    if sent != size {
        assert!(!published.exists());
        let expected = if size > LIMIT {
            io::ErrorKind::InvalidData
        } else {
            io::ErrorKind::UnexpectedEof
        };
        assert_eq!(result.unwrap_err().kind(), expected);
        return json!({"elapsed_us":elapsed, "bytes":sent, "published":false});
    }
    let cap = result.unwrap();
    let mut input = File::open(published).unwrap();
    assert_eq!(input.metadata().unwrap().len(), size as u64);
    let mut digest = Context::new(&SHA256);
    let mut chunk = [0; CHUNK];
    loop {
        let n = input.read(&mut chunk).unwrap();
        if n == 0 {
            break;
        }
        digest.update(&chunk[..n]);
    }
    let actual = digest.finish();
    assert_eq!(expected.as_ref(), actual.as_ref());
    json!({"elapsed_us":elapsed,"bytes":size,"reader_payload_bytes":cap,
        "published":true, "output_sha256":format!("{actual:?}")})
}

pub(crate) fn check_failures() {
    for buffered in [true, false] {
        for sent in [0, CHUNK - 1, CHUNK + 4] {
            trial(buffered, CHUNK + 5, sent);
        }
        trial(buffered, LIMIT + 1, 0);
        trial(buffered, 0, 0);
    }
}

pub(crate) async fn production_daemon(size: usize) -> Value {
    let state = TempStateDir::new();
    let target = DaemonTarget {
        state_dir: state.path(),
        idle_timeout: Duration::from_secs(15),
        verbose: false,
        daemon_executable: Some(Path::new(env!("CARGO_BIN_EXE_pleb"))),
    };
    let server = MockHttpServer::spawn(move |request| {
        let bytes = if request.path == "/warm" { 1 } else { size };
        MockHttpResponse::ok("application/octet-stream", vec![b'a'; bytes])
    })
    .await;
    let read = |url| async move {
        daemon_http_get_with_executable(target, None, DEADLINE, size, url).await
    };
    let warm = server.url("/warm");
    let measured = server.url("/measured");
    let warmed = read(&warm).await;
    let started = Instant::now();
    let outcome = read(&measured).await;
    let elapsed_us = started.elapsed().as_micros();
    let stopped = daemon_stop(state.path()).await.unwrap();
    assert!(stopped);
    warmed.unwrap();
    let response = outcome.unwrap();
    assert_eq!(response.body.len(), size);
    assert!(response.body.iter().all(|b| *b == b'a'));
    assert_eq!(server.hit_count(), 2);
    json!({"elapsed_us":elapsed_us,"body_bytes":size,"stopped":stopped})
}
