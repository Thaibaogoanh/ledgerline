//! Logins over a real socket, with a hand-written SCRAM client. Inside the
//! crate (not in `tests/`) because the client needs the private `crypto`.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use crate::auth::{set_password, Users};
use crate::crypto::{b64_decode, b64_encode, hmac, pbkdf2, sha256, xor};
use crate::pgwire::Server;
use crate::{Database, Options};

struct Env {
    dir: std::path::PathBuf,
    port: u16,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn start(tag: &str, max_connections: usize, login_timeout: Duration) -> Env {
    let dir = std::env::temp_dir().join(format!("loopdb-login-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("users.auth");
    set_password(&file, "bob", "other", 4096, None).unwrap();
    set_password(&file, "alice", "old password", 4096, Some(true)).unwrap();
    // A new password without the flag keeps the superuser attribute.
    set_password(&file, "alice", "s3cret, with = and ,p=", 4096, None).unwrap();
    let users = Users::load(&file).unwrap();
    assert!(users.is_superuser("alice") && !users.is_superuser("bob"));
    let db = Database::open(dir.join("l.db"), Options::default()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        Server::new(db, max_connections)
            .users(users)
            .login_timeout(login_timeout)
            .serve(listener)
    });
    Env { dir, port }
}

const PASSWORD: &str = "s3cret, with = and ,p=";

fn connect(port: u16, user: &str) -> TcpStream {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let mut b = 196608i32.to_be_bytes().to_vec();
    if !user.is_empty() {
        b.extend_from_slice(format!("user\0{user}\0").as_bytes());
    }
    b.extend_from_slice(b"database\0ledger\0\0");
    s.write_all(&(b.len() as i32 + 4).to_be_bytes()).unwrap();
    s.write_all(&b).unwrap();
    s
}

fn recv(s: &mut TcpStream) -> std::io::Result<(u8, Vec<u8>)> {
    let mut h = [0; 5];
    s.read_exact(&mut h)?;
    let len = i32::from_be_bytes(h[1..].try_into().unwrap());
    let mut b = vec![0; len as usize - 4];
    s.read_exact(&mut b)?;
    Ok((h[0], b))
}

fn send(s: &mut TcpStream, tag: u8, body: &[u8]) {
    let mut m = vec![tag];
    m.extend_from_slice(&(body.len() as i32 + 4).to_be_bytes());
    m.extend_from_slice(body);
    s.write_all(&m).unwrap();
}

fn auth_request(m: &(u8, Vec<u8>), code: i32) -> String {
    assert_eq!(m.0, b'R', "{}", String::from_utf8_lossy(&m.1));
    assert_eq!(m.1[..4], code.to_be_bytes());
    String::from_utf8(m.1[4..].to_vec()).unwrap()
}

fn sqlstate(m: &(u8, Vec<u8>)) -> String {
    assert_eq!(m.0, b'E');
    let field = m.1.split(|&b| b == 0).find(|f| f.first() == Some(&b'C'));
    String::from_utf8(field.unwrap()[1..].to_vec()).unwrap()
}

fn initial(first: &str) -> Vec<u8> {
    let mut b = b"SCRAM-SHA-256\0".to_vec();
    b.extend_from_slice(&(first.len() as i32).to_be_bytes());
    b.extend_from_slice(first.as_bytes());
    b
}

/// Log in; Err is the server's refusal. Also checks the server's signature.
/// The second value is the salt the server offered.
fn login(port: u16, user: &str, password: &str) -> (Result<TcpStream, String>, String) {
    let mut s = connect(port, user);
    assert_eq!(
        auth_request(&recv(&mut s).unwrap(), 10),
        "SCRAM-SHA-256\0\0"
    );
    let bare = "n=,r=client-nonce";
    send(&mut s, b'p', &initial(&format!("n,,{bare}")));
    let server_first = auth_request(&recv(&mut s).unwrap(), 11);
    let part = |k: &str| {
        let f = server_first.split(',').find_map(|a| a.strip_prefix(k));
        f.unwrap().to_string()
    };
    let (nonce, salt) = (part("r="), part("s="));
    assert!(nonce.len() > "client-nonce".len() + 16);
    let salted = pbkdf2(
        password.as_bytes(),
        &b64_decode(&salt).unwrap(),
        part("i=").parse().unwrap(),
    );
    let client_key = hmac(&salted, b"Client Key");
    let without_proof = format!("c=biws,r={nonce}");
    let msg = format!("{bare},{server_first},{without_proof}");
    let proof = xor(&client_key, &hmac(&sha256(&client_key), msg.as_bytes()));
    let last = format!("{without_proof},p={}", b64_encode(&proof));
    send(&mut s, b'p', last.as_bytes());
    let reply = recv(&mut s).unwrap();
    if reply.0 == b'E' {
        assert!(recv(&mut s).is_err(), "refused, so it must be closed");
        return (Err(sqlstate(&reply)), salt);
    }
    let want = b64_encode(&hmac(&hmac(&salted, b"Server Key"), msg.as_bytes()));
    assert_eq!(auth_request(&reply, 12), format!("v={want}"));
    assert_eq!(auth_request(&recv(&mut s).unwrap(), 0), "");
    while recv(&mut s).unwrap().0 != b'Z' {}
    (Ok(s), salt)
}

#[test]
fn only_the_right_password_gets_in() {
    let env = start("password", 16, Duration::from_secs(10));
    let mut s = login(env.port, "alice", PASSWORD).0.unwrap();
    send(&mut s, b'Q', b"SELECT 1\0");
    assert_eq!(recv(&mut s).unwrap().0, b'T');

    for (user, password) in [
        ("alice", "old password"), // replaced by the second set_password
        ("alice", "other"),        // bob's
        ("bob", PASSWORD),
        ("Alice", PASSWORD),
    ] {
        assert_eq!(login(env.port, user, password).0.unwrap_err(), "28P01");
    }
    // An unknown user goes through the same steps and gets the same answer,
    // with a salt that does not change between attempts.
    let (a, salt_a) = login(env.port, "mallory", PASSWORD);
    let (b, salt_b) = login(env.port, "mallory", PASSWORD);
    assert_eq!(
        (a.unwrap_err(), b.unwrap_err()),
        ("28P01".into(), "28P01".into())
    );
    assert_eq!(salt_a, salt_b);
}

#[test]
fn nothing_works_before_login() {
    let env = start("before", 16, Duration::from_secs(10));
    let hello = || {
        let mut s = connect(env.port, "alice");
        auth_request(&recv(&mut s).unwrap(), 10);
        s
    };
    // A query, extended-protocol messages, the wrong mechanism, garbage.
    let mut no_response = b"SCRAM-SHA-256\0".to_vec();
    no_response.extend_from_slice(&(-1i32).to_be_bytes());
    for (tag, body) in [
        (b'Q', b"SELECT 1\0".to_vec()),
        (b'P', b"\0SELECT 1\0\0\0".to_vec()),
        (b'S', vec![]),
        (b'p', b"PLAIN\0\0\0\0\0".to_vec()),
        (b'p', vec![]),
        (b'p', vec![0xff; 100]),
        (b'p', no_response),
        (b'p', initial("p=tls-unique,,n=,r=x")),
        (b'p', vec![b'x'; 9 << 10]),
    ] {
        let mut s = hello();
        send(&mut s, tag, &body);
        assert_eq!(sqlstate(&recv(&mut s).unwrap()), "08P01");
    }
    // A query right after server-first instead of the proof.
    let mut s = hello();
    send(&mut s, b'p', &initial("n,,n=,r=x"));
    auth_request(&recv(&mut s).unwrap(), 11);
    send(&mut s, b'Q', b"SELECT 1\0");
    assert_eq!(sqlstate(&recv(&mut s).unwrap()), "08P01");
    // A header announcing 2 GiB is refused without waiting for the body.
    let mut s = hello();
    s.write_all(&[b'p', 0x7f, 0xff, 0xff, 0xff]).unwrap();
    assert_eq!(sqlstate(&recv(&mut s).unwrap()), "08P01");

    let mut s = connect(env.port, "");
    assert_eq!(sqlstate(&recv(&mut s).unwrap()), "28000");
}

#[test]
fn strangers_cannot_hold_connection_slots() {
    let env = start("timeout", 2, Duration::from_millis(600));
    // One silent from the start, one sending a byte now and then, which would
    // defeat a timeout that restarts with every read.
    let silent = TcpStream::connect(("127.0.0.1", env.port)).unwrap();
    let mut drip = connect(env.port, "alice");
    auth_request(&recv(&mut drip).unwrap(), 10);
    let begun = Instant::now();
    let _ = drip.write_all(&[b'p', 0, 0, 8, 0]);
    while begun.elapsed() < Duration::from_millis(1500) {
        let _ = drip.write_all(b"x");
        std::thread::sleep(Duration::from_millis(50));
    }
    // Both slots are free again although neither client closed its socket...
    let first = login(env.port, "alice", PASSWORD).0.unwrap();
    let mut second = login(env.port, "alice", PASSWORD).0.unwrap();
    // ...and the limit does not apply once logged in.
    std::thread::sleep(Duration::from_millis(900));
    send(&mut second, b'Q', b"SELECT 1\0");
    assert_eq!(recv(&mut second).unwrap().0, b'T');
    drop((silent, drip, first));
}

/// Simple query; the SQLSTATE of the first error, if any.
fn simple(s: &mut TcpStream, sql: &str) -> Option<String> {
    send(s, b'Q', format!("{sql}\0").as_bytes());
    let mut error = None;
    loop {
        let m = recv(s).unwrap();
        match m.0 {
            b'E' if error.is_none() => error = Some(sqlstate(&m)),
            b'Z' => return error,
            _ => {}
        }
    }
}

/// The login decides the identity: the auth file says who is a superuser,
/// grants say what the others may do, and GRANT knows which accounts exist.
#[test]
fn privileges_follow_the_login() {
    let env = start("privileges", 16, Duration::from_secs(10));
    let mut alice = login(env.port, "alice", PASSWORD).0.unwrap();
    let mut bob = login(env.port, "bob", "other").0.unwrap();
    assert_eq!(
        simple(
            &mut alice,
            "CREATE TABLE t (a BIGINT); INSERT INTO t VALUES (1)"
        ),
        None
    );
    assert_eq!(
        simple(&mut bob, "SELECT * FROM t").as_deref(),
        Some("42501")
    );
    assert_eq!(
        simple(&mut bob, "CREATE TABLE b (a BIGINT)").as_deref(),
        Some("42501")
    );
    assert_eq!(simple(&mut alice, "GRANT SELECT ON t TO bob"), None);
    assert_eq!(simple(&mut bob, "SELECT * FROM t"), None);
    assert_eq!(
        simple(&mut bob, "INSERT INTO t VALUES (2)").as_deref(),
        Some("42501")
    );
    assert_eq!(
        simple(&mut alice, "GRANT SELECT ON t TO nobody").as_deref(),
        Some("42704")
    );
}

/// ParameterStatus `is_superuser`, sent right after login.
#[test]
fn is_superuser_is_reported_at_login() {
    let env = start("superuser-flag", 16, Duration::from_secs(10));
    for (user, password, want) in [("alice", PASSWORD, "on"), ("bob", "other", "off")] {
        let mut s = login(env.port, user, password).0.unwrap();
        send(&mut s, b'Q', b"SHOW is_superuser\0");
        let mut got = None;
        loop {
            let m = recv(&mut s).unwrap();
            if m.0 == b'D' {
                // DataRow: u16 count, i32 length, bytes
                got = Some(String::from_utf8(m.1[6..].to_vec()).unwrap());
            }
            if m.0 == b'Z' {
                break;
            }
        }
        assert_eq!(got.as_deref(), Some(want), "{user}");
    }
}
