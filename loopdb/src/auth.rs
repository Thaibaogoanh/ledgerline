//! SCRAM-SHA-256 password authentication (RFC 5802, RFC 7677), server side,
//! and the file that holds the accounts. See docs/loopdb/12-scram-authentication.md.
//!
//! ```text
//! client → n,,n=user,r=<client nonce>                          client-first
//! server → r=<client nonce><server nonce>,s=<salt>,i=<count>   server-first
//! client → c=biws,r=<both nonces>,p=<proof>                    client-final
//! server → v=<server signature>                                server-final
//! ```
//!
//! The password never crosses the network and the server never stores it: it
//! keeps `StoredKey` and `ServerKey`, derived from the password one way.
//! Types holding keys deliberately do not implement `Debug`, so that a
//! verifier cannot end up in a log by accident.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::path::Path;

use crate::crypto::{b64_decode, b64_encode, ct_eq, hmac, pbkdf2, random, sha256, xor, Digest};

pub const MECHANISM: &str = "SCRAM-SHA-256";
/// PostgreSQL's default, and the minimum RFC 7677 allows.
pub const DEFAULT_ITERATIONS: u32 = 4096;
const MAX_ITERATIONS: u32 = 10_000_000;
const SALT_LEN: usize = 16;

/// What the server stores for one account.
#[derive(Clone)]
pub struct Verifier {
    iterations: u32,
    salt: Vec<u8>,
    stored_key: Digest,
    server_key: Digest,
}

impl Verifier {
    /// Derive a verifier with a fresh random salt.
    pub fn new(password: &str, iterations: u32) -> Result<Verifier, String> {
        // RFC 5802 normalizes passwords with SASLprep, which changes nothing in
        // printable ASCII. Beyond that it needs Unicode tables we do not have,
        // and skipping it would lock users out depending on their client.
        if password.is_empty() || !password.bytes().all(|b| (0x20..0x7f).contains(&b)) {
            return Err("the password must be non-empty printable ASCII".into());
        }
        if !(DEFAULT_ITERATIONS..=MAX_ITERATIONS).contains(&iterations) {
            return Err(format!(
                "iterations must be between {DEFAULT_ITERATIONS} and {MAX_ITERATIONS}"
            ));
        }
        let mut salt = vec![0; SALT_LEN];
        random(&mut salt).map_err(|e| e.to_string())?;
        Ok(Verifier::derive(password, salt, iterations))
    }

    fn derive(password: &str, salt: Vec<u8>, iterations: u32) -> Verifier {
        let salted = pbkdf2(password.as_bytes(), &salt, iterations);
        Verifier {
            iterations,
            stored_key: sha256(&hmac(&salted, b"Client Key")),
            server_key: hmac(&salted, b"Server Key"),
            salt,
        }
    }

    /// PostgreSQL's `pg_authid.rolpassword` format:
    /// `SCRAM-SHA-256$<iterations>:<salt>$<StoredKey>:<ServerKey>`.
    pub fn encode(&self) -> String {
        format!(
            "{MECHANISM}${}:{}${}:{}",
            self.iterations,
            b64_encode(&self.salt),
            b64_encode(&self.stored_key),
            b64_encode(&self.server_key)
        )
    }

    pub fn parse(s: &str) -> Option<Verifier> {
        let rest = s.strip_prefix(MECHANISM)?.strip_prefix('$')?;
        let (params, keys) = rest.split_once('$')?;
        let (iterations, salt) = params.split_once(':')?;
        let (stored, server) = keys.split_once(':')?;
        let iterations = iterations.parse().ok()?;
        let salt = b64_decode(salt)?;
        if !(DEFAULT_ITERATIONS..=MAX_ITERATIONS).contains(&iterations) || salt.is_empty() {
            return None;
        }
        Some(Verifier {
            iterations,
            salt,
            stored_key: b64_decode(stored)?.try_into().ok()?,
            server_key: b64_decode(server)?.try_into().ok()?,
        })
    }
}

/// Accounts loaded from the auth file: one `user:verifier` per line, with
/// ` superuser` after the verifier for a superuser. Blank lines and lines
/// starting with `#` are ignored.
pub struct Users {
    users: HashMap<String, Verifier>,
    superusers: std::collections::HashSet<String>,
    /// Per-process key for the made-up salts of unknown users.
    mock_key: Digest,
    mock_iterations: u32,
}

fn valid_user(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('#')
        && name.trim() == name
        && !name.chars().any(|c| c == ':' || c.is_control())
}

impl Users {
    pub fn load(path: &Path) -> io::Result<Users> {
        Users::parse(&fs::read_to_string(path)?)
    }

    pub fn parse(text: &str) -> io::Result<Users> {
        let mut users = HashMap::new();
        let mut superusers = std::collections::HashSet::new();
        let mut mock_iterations = None;
        for (i, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            // Never quote the line itself: it may hold a secret.
            let bad = |why: &str| {
                io::Error::new(io::ErrorKind::InvalidData, format!("line {}: {why}", i + 1))
            };
            let (name, rest) = line.split_once(':').ok_or_else(|| bad("missing ':'"))?;
            if !valid_user(name) {
                return Err(bad("invalid user name"));
            }
            let mut fields = rest.split_whitespace();
            let verifier = fields.next().unwrap_or("");
            match (fields.next(), fields.next()) {
                (None, _) => {}
                (Some("superuser"), None) => {
                    superusers.insert(name.to_string());
                }
                _ => return Err(bad("unknown attribute after the verifier")),
            }
            let v = Verifier::parse(verifier).ok_or_else(|| bad("not a SCRAM-SHA-256 verifier"))?;
            mock_iterations.get_or_insert(v.iterations);
            if users.insert(name.to_string(), v).is_some() {
                return Err(bad("duplicate user"));
            }
        }
        let Some(mock_iterations) = mock_iterations else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "no accounts: nobody could log in",
            ));
        };
        let mut mock_key = [0; 32];
        random(&mut mock_key)?;
        Ok(Users {
            users,
            superusers,
            mock_key,
            mock_iterations,
        })
    }

    pub fn contains(&self, user: &str) -> bool {
        self.users.contains_key(user)
    }

    pub fn is_superuser(&self, user: &str) -> bool {
        self.superusers.contains(user)
    }

    pub fn any_superuser(&self) -> bool {
        !self.superusers.is_empty()
    }

    /// The verifier for `user`. An unknown user gets a made-up one, with a salt
    /// that stays the same on every attempt, so that the exchange does not
    /// reveal which accounts exist. The flag says whether the user is real.
    fn verifier(&self, user: &str) -> (Verifier, bool) {
        if let Some(v) = self.users.get(user) {
            return (v.clone(), true);
        }
        let salt = hmac(&self.mock_key, user.as_bytes())[..SALT_LEN].to_vec();
        let mock = Verifier {
            iterations: self.mock_iterations,
            salt,
            stored_key: self.mock_key,
            server_key: self.mock_key,
        };
        (mock, false)
    }
}

/// Add or replace one account in the auth file, atomically. `superuser`:
/// `Some` sets the flag, `None` keeps what the account had (no for a new one).
pub fn set_password(
    path: &Path,
    user: &str,
    password: &str,
    iterations: u32,
    superuser: Option<bool>,
) -> io::Result<()> {
    let invalid = |m: String| io::Error::new(io::ErrorKind::InvalidInput, m);
    if !valid_user(user) {
        return Err(invalid("invalid user name".into()));
    }
    let verifier = Verifier::new(password, iterations).map_err(invalid)?;
    let old = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    let was_superuser = || {
        old.lines().any(|l| {
            l.trim().split_once(':').is_some_and(|(u, rest)| {
                u == user && rest.split_whitespace().nth(1) == Some("superuser")
            })
        })
    };
    let mut entry = format!("{user}:{}", verifier.encode());
    if superuser.unwrap_or_else(was_superuser) {
        entry.push_str(" superuser");
    }
    let mut lines: Vec<&str> = old
        .lines()
        .filter(|l| l.trim().split_once(':').map(|(u, _)| u) != Some(user))
        .collect();
    lines.push(&entry);
    let text = lines.join("\n") + "\n";
    Users::parse(&text)?; // never replace a working file with a broken one

    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    let written = f.write_all(text.as_bytes()).and_then(|()| f.sync_all());
    drop(f);
    let renamed = written.and_then(|()| fs::rename(&tmp, path));
    if renamed.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    renamed.and_then(|()| crate::fileio::sync_parent_dir(path))
}

#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    /// The message does not follow the protocol.
    Malformed(&'static str),
    /// Wrong password or unknown user; the two must look the same.
    Denied,
}

/// One login attempt, between server-first and client-final.
pub struct Exchange {
    verifier: Verifier,
    known: bool,
    gs2_header: &'static str,
    nonce: String,
    /// `client-first-bare "," server-first`, the start of AuthMessage.
    transcript: String,
}

impl Exchange {
    /// Handle client-first; returns the exchange and server-first.
    pub fn start(
        users: &Users,
        user: &str,
        client_first: &str,
    ) -> Result<(Exchange, String), Failure> {
        let mut raw = [0u8; 18];
        // Without randomness a recorded login could be replayed: refuse.
        random(&mut raw).map_err(|_| Failure::Denied)?;
        Exchange::start_with(users.verifier(user), client_first, &b64_encode(&raw))
    }

    fn start_with(
        (verifier, known): (Verifier, bool),
        client_first: &str,
        server_nonce: &str,
    ) -> Result<(Exchange, String), Failure> {
        // "n,,": no channel binding. "y,,": the client could, but believes we
        // cannot, which is true without TLS. "p=..." would need TLS.
        let (gs2_header, bare) = ["n,,", "y,,"]
            .into_iter()
            .find_map(|h| Some((h, client_first.strip_prefix(h)?)))
            .ok_or(Failure::Malformed("unsupported channel binding or authzid"))?;
        let mut attrs = bare.split(',');
        // The name here is ignored, as in PostgreSQL: the startup packet's
        // counts, and libpq sends an empty one.
        if !attrs.next().is_some_and(|a| a.starts_with("n=")) {
            return Err(Failure::Malformed("expected user name attribute"));
        }
        let client_nonce = attrs
            .next()
            .and_then(|a| a.strip_prefix("r="))
            .filter(|n| !n.is_empty() && n.bytes().all(|b| (0x21..0x7f).contains(&b)))
            .ok_or(Failure::Malformed("expected nonce"))?;
        let nonce = format!("{client_nonce}{server_nonce}");
        let server_first = format!(
            "r={nonce},s={},i={}",
            b64_encode(&verifier.salt),
            verifier.iterations
        );
        let exchange = Exchange {
            verifier,
            known,
            gs2_header,
            nonce,
            transcript: format!("{bare},{server_first}"),
        };
        Ok((exchange, server_first))
    }

    /// Handle client-final; returns server-final if the password was right.
    pub fn finish(self, client_final: &str) -> Result<String, Failure> {
        let (without_proof, proof) = client_final
            .rsplit_once(",p=")
            .ok_or(Failure::Malformed("missing proof"))?;
        let proof: Digest = b64_decode(proof)
            .and_then(|p| p.try_into().ok())
            .ok_or(Failure::Malformed("invalid proof encoding"))?;
        let mut attrs = without_proof.split(',');
        let binding = attrs.next().and_then(|a| a.strip_prefix("c="));
        if binding != Some(b64_encode(self.gs2_header.as_bytes()).as_str()) {
            return Err(Failure::Malformed("channel binding check failed"));
        }
        if attrs.next().and_then(|a| a.strip_prefix("r=")) != Some(self.nonce.as_str()) {
            return Err(Failure::Malformed("nonce mismatch"));
        }

        // ClientProof = ClientKey XOR HMAC(StoredKey, AuthMessage). Undo the XOR
        // and check that the result hashes to StoredKey.
        let auth_message = format!("{},{without_proof}", self.transcript);
        let signature = hmac(&self.verifier.stored_key, auth_message.as_bytes());
        let client_key = xor(&proof, &signature);
        let matches = ct_eq(&sha256(&client_key), &self.verifier.stored_key);
        if !(matches && self.known) {
            return Err(Failure::Denied);
        }
        let v = hmac(&self.verifier.server_key, auth_message.as_bytes());
        Ok(format!("v={}", b64_encode(&v)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The example exchange of RFC 7677 §3 (user "user", password "pencil").
    const CLIENT_FIRST: &str = "n,,n=user,r=rOprNGfwEbeRWgbNEkqO";
    const SERVER_NONCE: &str = "%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0";
    const CLIENT_FINAL: &str = "c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,\
                                p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ=";

    fn rfc(password: &str, known: bool) -> Exchange {
        let salt = b64_decode("W22ZaJ0SNY7soEsUEjb6gQ==").unwrap();
        let v = Verifier::derive(password, salt, 4096);
        let (x, first) = Exchange::start_with((v, known), CLIENT_FIRST, SERVER_NONCE)
            .ok()
            .unwrap();
        assert_eq!(
            first,
            "r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096"
        );
        x
    }

    #[test]
    fn rfc7677_example_exchange() {
        assert_eq!(
            rfc("pencil", true).finish(CLIENT_FINAL).unwrap(),
            "v=6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4="
        );
    }

    #[test]
    fn wrong_password_unknown_user_and_tampering_are_refused() {
        assert_eq!(
            rfc("pencil2", true).finish(CLIENT_FINAL),
            Err(Failure::Denied)
        );
        assert_eq!(
            rfc("pencil", false).finish(CLIENT_FINAL),
            Err(Failure::Denied)
        );
        for (from, to) in [
            ("c=biws", "c=eSws"),   // claims a different gs2 header
            ("hNlF$k0", "hNlF$k1"), // someone else's nonce: a replay
            ("ndVQ=", "ndVQ"),
            (",p=", ",x="),
        ] {
            let msg = CLIENT_FINAL.replace(from, to);
            assert!(
                matches!(rfc("pencil", true).finish(&msg), Err(Failure::Malformed(_))),
                "{msg}"
            );
        }
        // An attribute that was not signed.
        let extra = CLIENT_FINAL.replace(",p=", ",x=1,p=");
        assert_eq!(rfc("pencil", true).finish(&extra), Err(Failure::Denied));
    }

    #[test]
    fn malformed_client_first() {
        let v = Verifier::derive("x", vec![1; 16], 4096);
        for bad in [
            "",
            "n,,",
            "n,,n=u",
            "n,,n=u,r=",
            "n,a=x,n=u,r=abc",
            "p=tls-unique,,n=u,r=abc",
            "n,,m=ext,n=u,r=abc",
            "n,,r=abc,n=u",
            "n,,n=u,r=a\u{e9}",
        ] {
            assert!(
                matches!(
                    Exchange::start_with((v.clone(), true), bad, "s"),
                    Err(Failure::Malformed(_))
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn verifier_text_round_trip_and_password_rules() {
        let v = Verifier::new("s3cret", 5000).ok().unwrap();
        let again = Verifier::parse(&v.encode()).unwrap();
        assert!(v.encode() == again.encode() && again.iterations == 5000);
        for bad in ["", "m\u{1ead}t kh\u{1ea9}u", "tab\tbed"] {
            assert!(Verifier::new(bad, 4096).is_err());
        }
        assert!(Verifier::new("x", 1000).is_err());
        for bad in [
            "md5abc",
            "SCRAM-SHA-256$1:AAAA$AAAA:AAAA",
            "SCRAM-SHA-256$4096:$:",
        ] {
            assert!(Verifier::parse(bad).is_none());
        }
    }

    #[test]
    fn unknown_users_get_a_stable_believable_salt() {
        let v = Verifier::new("pw", 9000).ok().unwrap();
        let users = Users::parse(&format!("# team\n\nalice:{}\n", v.encode()))
            .ok()
            .unwrap();
        let (a, known) = users.verifier("mallory");
        let (b, _) = users.verifier("mallory");
        let (c, _) = users.verifier("trent");
        assert!(!known && a.salt == b.salt && a.salt != c.salt);
        assert_eq!((a.salt.len(), a.iterations), (SALT_LEN, 9000));
        assert!(users.verifier("alice").1);
    }

    #[test]
    fn auth_file_errors_name_the_line_but_not_its_content() {
        let e = Users::parse("# ok\nbob:hunter2\n")
            .err()
            .unwrap()
            .to_string();
        assert!(e.contains("line 2") && !e.contains("hunter2"), "{e}");
        assert!(Users::parse("# nobody\n").is_err());
    }
}
