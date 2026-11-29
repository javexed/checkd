//! `checkd sign`: the keys that sign the agents' binaries, kept by whoever
//! builds them (in a password manager), never by nuthatch, which is given
//! their certificates only.
//!
//! - `checkd sign --new-keys <dir>`: two Ed25519 keys, a signing key and a
//!   recovery key, each said once as a line of text to save, then asked
//!   back; their certificates go into `<dir>`.
//! - `checkd sign <dir>`: signs the binaries of `<dir>` (as
//!   `scripts/build-agents.sh` writes them, with their `SHA256SUMS`) into
//!   `<dir>/SIGNATURES`, a line for each: file, SHA-256, time, signature.
//! - `checkd sign --replace-key <cert> <dir>`: a handover to the key of
//!   `<cert>` in place of a lost signing key, signed by the recovery key,
//!   which stays, into `<dir>/KEYS`. Agents take it as they take an
//!   update. A lost recovery key is not replaced so: agents are installed
//!   again, with new keys.
//!
//! A key is asked for without showing it, and is never written to a file.

use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

use crate::update::{hex, keys_statement, now, sha256, signers_in, statement};

/// What a key's text begins with: then its 32-byte Ed25519 seed in hex.
const PREFIX: &str = "checkd-key-1:";

#[derive(Debug, PartialEq)]
pub enum SignArgs {
    NewKeys(PathBuf),
    Sign(PathBuf),
    ReplaceKey(PathBuf, PathBuf),
}

pub fn parse(mut args: impl Iterator<Item = String>) -> Result<SignArgs, String> {
    const HOW: &str = "usage: checkd sign --new-keys <dir> | checkd sign <dir> | checkd sign --replace-key <cert> <dir>";
    let first = args.next().ok_or(HOW)?;
    let asked = match first.as_str() {
        "--new-keys" => SignArgs::NewKeys(PathBuf::from(args.next().ok_or(HOW)?)),
        "--replace-key" => {
            let cert = args.next().ok_or(HOW)?;
            SignArgs::ReplaceKey(PathBuf::from(cert), PathBuf::from(args.next().ok_or(HOW)?))
        }
        dir if !dir.starts_with('-') => SignArgs::Sign(PathBuf::from(dir)),
        _ => return Err(HOW.into()),
    };
    match args.next() {
        None => Ok(asked),
        Some(_) => Err(HOW.into()),
    }
}

pub fn run(asked: SignArgs) -> Result<(), String> {
    match asked {
        SignArgs::NewKeys(dir) => new_keys(&dir),
        SignArgs::Sign(dir) => {
            let seed = read_key(&ask("Signing key: ")?)?;
            let n = sign_dir(&dir, &seed, now())?;
            println!("Signed {n} binaries: {}", dir.join("SIGNATURES").display());
            Ok(())
        }
        SignArgs::ReplaceKey(cert, dir) => {
            let new = std::fs::read_to_string(&cert).map_err(|err| format!("cannot read {}: {err}", cert.display()))?;
            let seed = read_key(&ask("Recovery key: ")?)?;
            let text = handover(&seed, &new, now())?;
            write_file(&dir.join("KEYS"), &text)?;
            println!(
                "Wrote {}. nuthatch takes the new keys from it and hands them to the agents; sign the next build with the new key.",
                dir.join("KEYS").display()
            );
            Ok(())
        }
    }
}

fn new_keys(dir: &Path) -> Result<(), String> {
    for name in ["signing.crt", "recovery.crt"] {
        if dir.join(name).exists() {
            return Err(format!("{} is there already: nothing changed", dir.join(name).display()));
        }
    }
    let (signing, recovery) = (new_seed()?, new_seed()?);
    // To the terminal, when there is one: not into a file stdout goes to.
    let mut shown: Box<dyn Write> = match std::fs::OpenOptions::new().write(true).open("/dev/tty") {
        Ok(tty) => Box::new(tty),
        Err(_) => Box::new(std::io::stdout()),
    };
    writeln!(
        shown,
        "Two keys sign the agents' binaries. Save each in your password manager now, as two entries;\n\
         nuthatch never has them, and without them no new agent binary can be signed.\n\n\
         Signing key, for each new build:\n\n    {}\n\n\
         Recovery key, to replace a lost signing key (keep it apart, also on paper):\n\n    {}\n",
        key_text(&signing),
        key_text(&recovery)
    )
    .and_then(|()| shown.flush())
    .map_err(|err| format!("cannot show the keys: {err}"))?;
    drop(shown);
    for (name, seed) in [("signing", &signing), ("recovery", &recovery)] {
        let mut tries = 0;
        loop {
            let back = ask(&format!("Paste the {name} key back from your password manager: "))?;
            if read_key(&back).ok().as_ref() == Some(seed) {
                break;
            }
            tries += 1;
            if tries == 3 {
                return Err(format!("the {name} key pasted back is not the one shown: nothing written"));
            }
            eprintln!("That is not the {name} key shown above.");
        }
    }
    std::fs::create_dir_all(dir).map_err(|err| format!("cannot make {}: {err}", dir.display()))?;
    write_file(&dir.join("signing.crt"), &certificate(&signing, "checkd agent signing key")?)?;
    write_file(&dir.join("recovery.crt"), &certificate(&recovery, "checkd agent recovery key")?)?;
    println!(
        "Wrote signing.crt and recovery.crt to {}: give both to nuthatch (Config, Agent signing, Offline keys).",
        dir.display()
    );
    Ok(())
}

/// Signs each binary of `SHA256SUMS` in `dir`, after reading it again.
pub fn sign_dir(dir: &Path, seed: &[u8; 32], time: u64) -> Result<usize, String> {
    let sums = std::fs::read_to_string(dir.join("SHA256SUMS")).map_err(|err| format!("cannot read {}: {err}", dir.join("SHA256SUMS").display()))?;
    let pair = key_pair(seed);
    let mut out = String::new();
    let mut n = 0;
    for line in sums.lines() {
        let Some((sum, file)) = line.split_once(char::is_whitespace) else { continue };
        let file = file.trim_start().trim_start_matches('*');
        if !file.starts_with("checkd-agent-") || file.contains('/') {
            continue;
        }
        let bytes = std::fs::read(dir.join(file)).map_err(|err| format!("cannot read {}: {err}", dir.join(file).display()))?;
        if sha256(&bytes) != sum {
            return Err(format!("{file} does not match its SHA256SUMS line: nothing signed"));
        }
        let signature = pair.sign(statement(file, sum, time).as_bytes());
        out.push_str(&format!("{file} {sum} {time} {}\n", hex(signature.as_ref())));
        n += 1;
    }
    if n == 0 {
        return Err(format!("no checkd-agent binaries in {}", dir.join("SHA256SUMS").display()));
    }
    write_file(&dir.join("SIGNATURES"), &out)?;
    Ok(n)
}

/// A handover to the key of `new` (one certificate, PEM) as the signing
/// key, and to the recovery key `seed`, which signs it.
pub fn handover(seed: &[u8; 32], new: &str, time: u64) -> Result<String, String> {
    // The certificate alone, whatever else the file holds.
    let blocks: Vec<&str> = new.match_indices("-----BEGIN CERTIFICATE-----").map(|(at, _)| &new[at..]).collect();
    let [block] = blocks.as_slice() else {
        return Err("the file given holds not one certificate".into());
    };
    let end = block.find("-----END CERTIFICATE-----").ok_or("the certificate given has no end")? + "-----END CERTIFICATE-----".len();
    let cert = format!("{}\n", &block[..end]);
    let given = signers_in(cert.as_bytes());
    if given.is_empty() {
        return Err("the certificate given holds no key".into());
    }
    let own = certificate(seed, "checkd agent recovery key")?;
    if signers_in(own.as_bytes()).first().map(|k| k.id) == given.first().map(|k| k.id) {
        return Err("the certificate given is the recovery key's".into());
    }
    let said = keys_statement(time, &[cert, own]);
    let signature = key_pair(seed).sign(said.as_bytes());
    Ok(format!("{said}signature {}\n", hex(signature.as_ref())))
}

fn new_seed() -> Result<[u8; 32], String> {
    use ring::rand::SecureRandom;
    let mut seed = [0u8; 32];
    ring::rand::SystemRandom::new().fill(&mut seed).map_err(|_| "no random numbers here")?;
    Ok(seed)
}

fn key_text(seed: &[u8; 32]) -> String {
    format!("{PREFIX}{}", hex(seed))
}

fn read_key(text: &str) -> Result<[u8; 32], String> {
    let found = text.trim().strip_prefix(PREFIX).ok_or("not a key: it begins with checkd-key-1:")?;
    let mut seed = [0u8; 32];
    if found.len() != 64 {
        return Err("not a key: 64 hex digits follow checkd-key-1:".into());
    }
    for (i, out) in seed.iter_mut().enumerate() {
        *out = u8::from_str_radix(&found[i * 2..i * 2 + 2], 16).map_err(|_| "not a key: 64 hex digits follow checkd-key-1:")?;
    }
    Ok(seed)
}

fn key_pair(seed: &[u8; 32]) -> ring::signature::Ed25519KeyPair {
    // A seed of 32 bytes is always a key.
    ring::signature::Ed25519KeyPair::from_seed_unchecked(seed).expect("an Ed25519 seed")
}

/// A certificate of the key, signed by itself: agents and nuthatch take
/// its key only, not who issued it or until when.
fn certificate(seed: &[u8; 32], name: &str) -> Result<String, String> {
    // PKCS#8 v1 of an Ed25519 key: its algorithm, then the seed.
    let mut pkcs8 = vec![0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20];
    pkcs8.extend_from_slice(seed);
    let key = rcgen::KeyPair::try_from(pkcs8.as_slice()).map_err(|err| err.to_string())?;
    let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).map_err(|err| err.to_string())?;
    params.distinguished_name.push(rcgen::DnType::CommonName, name);
    Ok(params.self_signed(&key).map_err(|err| err.to_string())?.pem())
}

fn write_file(path: &Path, text: &str) -> Result<(), String> {
    std::fs::write(path, text).map_err(|err| format!("cannot write {}: {err}", path.display()))
}

/// A line from the terminal, not shown as it is typed or pasted; or from
/// stdin when that is not a terminal.
fn ask(prompt: &str) -> Result<String, String> {
    let stdin = std::io::stdin();
    let terminal = stdin.is_terminal();
    if terminal {
        eprint!("{prompt}");
        let _ = std::io::stderr().flush();
    }
    let hidden = terminal.then(Hidden::new).flatten();
    let mut line = String::new();
    let read = stdin.lock().read_line(&mut line);
    drop(hidden);
    if terminal {
        eprintln!();
    }
    match read {
        Ok(0) => Err("nothing given".into()),
        Ok(_) => Ok(line.trim().to_string()),
        Err(err) => Err(err.to_string()),
    }
}

/// The terminal's echo, off while this lives, and put back too when the
/// program is interrupted while it is off.
struct Hidden {
    #[cfg(unix)]
    before: libc::termios,
}

#[cfg(unix)]
static mut BEFORE: Option<libc::termios> = None;
#[cfg(unix)]
const SIGNALS: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];
/// What the signals did before, put back after.
#[cfg(unix)]
static mut HANDLERS: [libc::sighandler_t; 3] = [libc::SIG_DFL; 3];

#[cfg(unix)]
extern "C" fn put_back(signal: libc::c_int) {
    // Only what may be done in a signal handler: put the echo back, end.
    unsafe {
        if let Some(before) = *std::ptr::addr_of!(BEFORE) {
            libc::tcsetattr(0, libc::TCSANOW, &before);
        }
        libc::_exit(128 + signal);
    }
}

impl Hidden {
    #[cfg(unix)]
    fn new() -> Option<Hidden> {
        let mut before: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(0, &mut before) } != 0 {
            return None;
        }
        unsafe {
            *std::ptr::addr_of_mut!(BEFORE) = Some(before);
            for (i, signal) in SIGNALS.into_iter().enumerate() {
                (*std::ptr::addr_of_mut!(HANDLERS))[i] = libc::signal(signal, put_back as extern "C" fn(libc::c_int) as libc::sighandler_t);
            }
        }
        let mut quiet = before;
        quiet.c_lflag &= !libc::ECHO;
        if unsafe { libc::tcsetattr(0, libc::TCSANOW, &quiet) } != 0 {
            Self::release();
            return None;
        }
        Some(Hidden { before })
    }

    /// The signals as they were before.
    #[cfg(unix)]
    fn release() {
        unsafe {
            for (i, signal) in SIGNALS.into_iter().enumerate() {
                libc::signal(signal, (*std::ptr::addr_of!(HANDLERS))[i]);
            }
            *std::ptr::addr_of_mut!(BEFORE) = None;
        }
    }

    #[cfg(not(unix))]
    fn new() -> Option<Hidden> {
        None
    }
}

impl Drop for Hidden {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            unsafe {
                libc::tcsetattr(0, libc::TCSANOW, &self.before);
            }
            Self::release();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::Signers;

    fn signers(pems: &[&str]) -> Signers {
        Signers { keys: pems.iter().flat_map(|p| signers_in(p.as_bytes())).collect(), at: 0 }
    }

    #[test]
    fn asked_for() {
        let parse = |a: &[&str]| parse(a.iter().map(|s| s.to_string()));
        assert_eq!(parse(&["--new-keys", "k"]), Ok(SignArgs::NewKeys("k".into())));
        assert_eq!(parse(&["dist/agent"]), Ok(SignArgs::Sign("dist/agent".into())));
        assert_eq!(parse(&["--replace-key", "new.crt", "d"]), Ok(SignArgs::ReplaceKey("new.crt".into(), "d".into())));
        assert!(parse(&[]).is_err());
        assert!(parse(&["--new-keys"]).is_err());
        assert!(parse(&["--other"]).is_err());
        assert!(parse(&["a", "b"]).is_err());
    }

    #[test]
    fn a_key_as_text() {
        let seed = new_seed().unwrap();
        let text = key_text(&seed);
        assert_eq!(text.len(), PREFIX.len() + 64);
        assert_eq!(read_key(&format!("  {text}\n")).unwrap(), seed);
        assert!(read_key(&text[1..]).is_err());
        assert!(read_key(&text[..text.len() - 1]).is_err());
        assert!(read_key(&format!("{PREFIX}{}", "zz".repeat(32))).is_err());
    }

    #[test]
    fn binaries_signed_as_agents_check_them() {
        let dir = std::env::temp_dir().join(format!("checkd-sign-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = (b"linux binary".to_vec(), b"windows binary".to_vec());
        std::fs::write(dir.join("checkd-agent-linux-x86_64"), &a).unwrap();
        std::fs::write(dir.join("checkd-agent-windows-x86_64.exe"), &b).unwrap();
        std::fs::write(
            dir.join("SHA256SUMS"),
            format!("{}  checkd-agent-linux-x86_64\n{}  checkd-agent-windows-x86_64.exe\n{}  VERSION\n", sha256(&a), sha256(&b), sha256(b"x")),
        )
        .unwrap();
        let seed = new_seed().unwrap();
        assert_eq!(sign_dir(&dir, &seed, 1_800_000_000).unwrap(), 2);
        let keys = signers(&[&certificate(&seed, "test").unwrap()]);
        let other = signers(&[&certificate(&new_seed().unwrap(), "other").unwrap()]);
        let written = std::fs::read_to_string(dir.join("SIGNATURES")).unwrap();
        for line in written.lines() {
            let [file, sum, time, signature] = line.split(' ').collect::<Vec<_>>()[..] else { panic!("{line}") };
            let signature = crate::update::unhex(signature).unwrap();
            let time: u64 = time.parse().unwrap();
            assert!(keys.signs(file, sum, time, &signature), "{line}");
            assert!(!other.signs(file, sum, time, &signature), "{line}");
        }
        // A binary changed since its sum was written is not signed.
        std::fs::write(dir.join("checkd-agent-linux-x86_64"), b"changed").unwrap();
        assert!(sign_dir(&dir, &seed, 1_800_000_001).unwrap_err().contains("does not match"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_lost_key_handed_over() {
        let (signing, recovery, new, stranger) = (new_seed().unwrap(), new_seed().unwrap(), new_seed().unwrap(), new_seed().unwrap());
        let pinned = signers(&[&certificate(&signing, "s").unwrap(), &certificate(&recovery, "r").unwrap()]);
        let new_cert = certificate(&new, "new").unwrap();
        let t = 1_700_000_000;

        let text = handover(&recovery, &new_cert, t).unwrap();
        let next = pinned.handed_over(&text, now()).unwrap();
        assert_eq!(next.at, t);
        assert_eq!(next.keys.len(), 2);
        // The new key signs; the lost one no longer does; the recovery key still does.
        let sig = |seed: &[u8; 32]| key_pair(seed).sign(statement("f", "s", 1).as_bytes()).as_ref().to_vec();
        assert!(next.signs("f", "s", 1, &sig(&new)));
        assert!(next.signs("f", "s", 1, &sig(&recovery)));
        assert!(!next.signs("f", "s", 1, &sig(&signing)));

        // Only the recovery key hands over: not a stranger, not the signing key.
        assert!(pinned.handed_over(&handover(&stranger, &new_cert, t).unwrap(), now()).unwrap_err().contains("not signed"));
        assert!(pinned.handed_over(&handover(&signing, &new_cert, t).unwrap(), now()).unwrap_err().contains("not signed"));
        // Not again, nor an older one, nor one from the future.
        let another = certificate(&new_seed().unwrap(), "another").unwrap();
        assert!(next.handed_over(&handover(&recovery, &another, t).unwrap(), now()).unwrap_err().contains("no later"));
        assert!(next.handed_over(&handover(&recovery, &new_cert, t + 1).unwrap(), now()).unwrap_err().contains("no new signing key"));
        assert!(pinned.handed_over(&handover(&recovery, &new_cert, now() + 3 * 86400).unwrap(), now()).unwrap_err().contains("future"));
        // To a signing key it has already (the lost one): no handover.
        assert!(pinned.handed_over(&handover(&recovery, &certificate(&signing, "s").unwrap(), t).unwrap(), now()).unwrap_err().contains("no new signing key"));
        // Changed after it was signed, or not one at all.
        assert!(pinned.handed_over(&text.replacen("1700000000", "1700000009", 1), now()).is_err());
        assert!(pinned.handed_over(&text.replacen("\n1700000000\n", "\n+1700000000\n", 1), now()).is_err());
        assert!(pinned.handed_over(&text.replace('\n', "\r\n"), now()).is_err());
        assert!(pinned.handed_over("hello", now()).is_err());
        let (head, sig) = text.rsplit_once("signature ").unwrap();
        assert!(pinned.handed_over(&format!("{head}signature {}", sig.to_uppercase()), now()).unwrap_err().contains("not hex"));
        // The recovery key cannot be handed to itself; a file of two certificates, or none, is refused.
        assert!(handover(&recovery, &certificate(&recovery, "again").unwrap(), t).unwrap_err().contains("recovery key"));
        assert!(handover(&recovery, &format!("{new_cert}{new_cert}"), t).unwrap_err().contains("not one certificate"));
        assert!(handover(&recovery, "not a certificate", t).is_err());
        // What else the file holds is left out.
        // A key's block, made here so that no such text sits in the source.
        let label = ["PRIV", "ATE KEY"].concat();
        let with_key = format!("-----BEGIN {label}-----\nMC4CAQ\n-----END {label}-----\n{new_cert}");
        let clean = handover(&recovery, &with_key, t).unwrap();
        assert!(!clean.contains(&label));
        assert!(pinned.handed_over(&clean, now()).is_ok());
        // One key (kept by nuthatch, from before) hands over to two.
        let one = signers(&[&certificate(&signing, "s").unwrap()]);
        let said = keys_statement(t, &[new_cert.clone(), certificate(&recovery, "r").unwrap()]);
        let from_one = format!("{said}signature {}\n", hex(key_pair(&signing).sign(said.as_bytes()).as_ref()));
        assert_eq!(one.handed_over(&from_one, now()).unwrap().keys.len(), 2);
    }

    #[test]
    fn a_handover_with_an_answer() {
        let (signing, recovery, new) = (new_seed().unwrap(), new_seed().unwrap(), new_seed().unwrap());
        let pinned = signers(&[&certificate(&signing, "s").unwrap(), &certificate(&recovery, "r").unwrap()]);
        let dir = std::env::temp_dir().join(format!("checkd-answer-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("checkd-agent");
        let text = handover(&recovery, &certificate(&new, "n").unwrap(), 300).unwrap();
        let answer = format!("keys {}\nupdate checkd-agent-linux-x86_64 {} 301 ab", hex(text.as_bytes()), "0".repeat(64));

        let mut held = Some(pinned.clone());
        let rest = crate::update::keys_in(&answer, &mut held, &exe, |_| {}).unwrap();
        assert!(rest.starts_with("update checkd-agent-linux-x86_64 "));
        assert_eq!(held.as_ref().unwrap().at, 300);
        assert_eq!(std::fs::read_to_string(dir.join("checkd-agent.keys")).unwrap(), format!("{}\n", hex(text.as_bytes())));
        // An answer without one is left as it is.
        assert_eq!(crate::update::keys_in("none", &mut held, &exe, |_| {}).unwrap(), "none");
        // The same handover again is passed over, and the rest read: nothing more kept.
        assert!(crate::update::keys_in(&answer, &mut held, &exe, |_| {}).unwrap().starts_with("update "));
        assert_eq!(std::fs::read_to_string(dir.join("checkd-agent.keys")).unwrap().lines().count(), 1);
        assert_eq!(held.as_ref().unwrap().at, 300);
        // Nor taken by an agent that takes unsigned binaries.
        assert!(crate::update::keys_in(&answer, &mut None, &exe, |_| {}).unwrap().starts_with("update "));
        assert!(crate::update::keys_in("keys zz\nnone", &mut held, &exe, |_| {}).unwrap() == "none");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_time_of_the_keys_installed() {
        let (signing, recovery, old, new) = (new_seed().unwrap(), new_seed().unwrap(), new_seed().unwrap(), new_seed().unwrap());
        let dir = std::env::temp_dir().join(format!("checkd-keys-at-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Installed after a handover at 500: one from before is not taken.
        let file = dir.join("signer.crt");
        std::fs::write(&file, format!("{}500\n{}{}", crate::update::KEYS_AT, certificate(&signing, "s").unwrap(), certificate(&recovery, "r").unwrap())).unwrap();
        let pinned = crate::update::read_signer(&file).unwrap();
        assert_eq!((pinned.at, pinned.keys.len()), (500, 2));
        assert!(pinned.handed_over(&handover(&recovery, &certificate(&old, "o").unwrap(), 400).unwrap(), now()).unwrap_err().contains("no later"));
        assert!(pinned.handed_over(&handover(&recovery, &certificate(&new, "n").unwrap(), 600).unwrap(), now()).is_ok());
        std::fs::write(&file, format!("{}soon\n{}", crate::update::KEYS_AT, certificate(&signing, "s").unwrap())).unwrap();
        assert!(crate::update::read_signer(&file).unwrap_err().contains("not a time"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn handovers_taken_again_at_each_start() {
        let (signing, recovery, second, third) = (new_seed().unwrap(), new_seed().unwrap(), new_seed().unwrap(), new_seed().unwrap());
        let pinned = signers(&[&certificate(&signing, "s").unwrap(), &certificate(&recovery, "r").unwrap()]);
        let dir = std::env::temp_dir().join(format!("checkd-handovers-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("checkd-agent");
        let one = handover(&recovery, &certificate(&second, "2").unwrap(), 100).unwrap();
        let two = handover(&recovery, &certificate(&third, "3").unwrap(), 200).unwrap();
        // One that does not follow (signed by a stranger) is passed over.
        let stray = handover(&new_seed().unwrap(), &certificate(&third, "3").unwrap(), 150).unwrap();
        let lines: Vec<String> = [&one, &stray, &two].iter().map(|t| hex(t.as_bytes())).collect();
        std::fs::write(dir.join("checkd-agent.keys"), lines.join("\n") + "\n").unwrap();
        let mut now = pinned.clone();
        crate::update::take_handovers(&exe, &mut now);
        assert_eq!(now.at, 200);
        // A handover taken stays taken on a start with the clock far behind it.
        let ahead = handover(&recovery, &certificate(&new_seed().unwrap(), "4").unwrap(), super::now() + 2 * 86400);
        assert!(now.handed_over(&ahead.clone().unwrap(), super::now()).is_err());
        std::fs::write(dir.join("checkd-agent.keys"), format!("{}\n{}\n", lines.join("\n"), hex(ahead.unwrap().as_bytes()))).unwrap();
        let mut later = pinned.clone();
        crate::update::take_handovers(&exe, &mut later);
        assert!(later.at > 200);
        let sig = |seed: &[u8; 32]| key_pair(seed).sign(statement("f", "s", 1).as_bytes()).as_ref().to_vec();
        assert!(now.signs("f", "s", 1, &sig(&third)));
        assert!(!now.signs("f", "s", 1, &sig(&second)));
        assert!(!now.signs("f", "s", 1, &sig(&signing)));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
