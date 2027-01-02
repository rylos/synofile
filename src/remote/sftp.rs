//! SFTP servers, with russh. The library is async: each connection keeps
//! a small runtime of its own and every call waits on it, so the rest of
//! SynoFile stays plain threads.

use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use russh::keys::ssh_key::{HashAlg, LineEnding};
use russh::keys::{PrivateKey, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh_sftp::client::{Config, SftpSession};
use russh_sftp::protocol::{FileAttributes, OpenFlags, StatusCode};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::runtime::Runtime;

use super::{Conn, Entry, Fs, Reader, Writer, errno};

const TIMEOUT: Duration = Duration::from_secs(20);
/// How long the server may take to confirm what was written: a busy disk
/// may need a while.
const WRITE_TIMEOUT: Duration = Duration::from_secs(60);
/// The library's own limit for a write, in seconds: out of the way. Its clock
/// also runs while a job is paused, and the first write after a long pause
/// would find the earlier ones expired. `watched` counts only while waiting.
const WRITE_LIBRARY_LIMIT: u64 = 30 * 86_400;

type Link = Arc<russh::client::Handle<Check>>;

/// Waits for `work`, but not on a connection that is gone: the library never
/// answers the writes still waiting when it ends.
async fn watched<T>(link: &Link, limit: Duration, work: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    let gone = async {
        while !link.is_closed() {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    };
    tokio::select! {
        biased;
        r = work => r,
        () = gone => Err(errno(libc::ECONNRESET)),
        () = tokio::time::sleep(limit) => Err(errno(libc::ETIMEDOUT)),
    }
}

pub struct Sftp {
    rt: Arc<Runtime>,
    sftp: Arc<SftpSession>,
    link: Link,
    /// the server's key as seen on this connection
    pub host_key: String,
    /// where the user lands, absolute
    pub home: String,
}

/// Accepts the server's key when it is the one remembered. When none is
/// yet, only where it can be remembered: in the package's own processes,
/// which keep the connections (see `remote::may_pin`). Anywhere else an
/// unknown key would be taken on trust again and again, never pinned.
pub struct Check {
    expected: String,
    learn: bool,
    seen: Arc<Mutex<String>>,
}

impl Check {
    fn accepts(&self, seen: &str) -> bool {
        if self.expected.is_empty() { self.learn } else { self.expected == seen }
    }
}

impl russh::client::Handler for Check {
    type Error = russh::Error;
    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        let seen = key.public_key().fingerprint(HashAlg::Sha256).to_string();
        let ok = self.accepts(&seen);
        *self.seen.lock().unwrap() = seen;
        Ok(ok)
    }
}

/// Why a server's key was refused.
fn unknown_key(expected: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        if expected.is_empty() {
            t!("la chiave del server non è ancora verificata: apri Modifica connessione e salva", "the server's key is not verified yet: open Edit connection and save")
        } else {
            t!("la chiave del server è cambiata dall'ultima connessione: se è giusto, spunta «dimentica» in Modifica connessione", "the server's key changed since the last connection: if that is right, tick “forget” in Edit connection")
        },
    )
}

/// The server's key as SFTP would see it, without logging in: for the
/// first connection, to pin it (`remote::pin_host_key`).
pub fn server_key(conn: &Conn, timeout: Duration) -> io::Result<String> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let seen = Arc::new(Mutex::new(String::new()));
    let check = Check { expected: String::new(), learn: true, seen: Arc::clone(&seen) };
    let port = if conn.port == 0 { 22 } else { conn.port };
    let host = conn.host.trim().to_string();
    rt.block_on(async {
        let config = Arc::new(russh::client::Config::default());
        match tokio::time::timeout(timeout, russh::client::connect(config, (host.as_str(), port), check)).await {
            Err(_) => Err(errno(libc::ETIMEDOUT)),
            Ok(Err(e)) => Err(other(e)),
            Ok(Ok(session)) => {
                let _ = session.disconnect(russh::Disconnect::ByApplication, "", "").await;
                Ok(())
            }
        }
    })?;
    let key = seen.lock().unwrap().clone();
    if key.is_empty() { Err(other("no host key")) } else { Ok(key) }
}

fn other(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}

fn map(e: russh_sftp::client::error::Error) -> io::Error {
    use russh_sftp::client::error::Error;
    match e {
        Error::Status(s) => match s.status_code {
            StatusCode::NoSuchFile => errno(libc::ENOENT),
            StatusCode::PermissionDenied => errno(libc::EACCES),
            StatusCode::Eof => io::Error::from(io::ErrorKind::UnexpectedEof),
            StatusCode::OpUnsupported => errno(libc::EOPNOTSUPP),
            _ if s.error_message.is_empty() => other(s.status_code),
            _ => other(s.error_message),
        },
        Error::Timeout => errno(libc::ETIMEDOUT),
        e => other(e),
    }
}

impl Sftp {
    pub fn connect(conn: &Conn) -> io::Result<Self> {
        let rt = Arc::new(tokio::runtime::Builder::new_current_thread().enable_all().build()?);
        let seen = Arc::new(Mutex::new(String::new()));
        let learn = conn.host_key.is_empty() && super::may_pin();
        let check = Check { expected: conn.host_key.clone(), learn, seen: Arc::clone(&seen) };
        let port = if conn.port == 0 { 22 } else { conn.port };
        let host = conn.host.trim().to_string();
        let result = rt.block_on(async {
            let config = Arc::new(russh::client::Config { inactivity_timeout: Some(Duration::from_secs(600)), ..Default::default() });
            let mut session = match tokio::time::timeout(TIMEOUT, russh::client::connect(config, (host.as_str(), port), check)).await {
                Err(_) => return Err(errno(libc::ETIMEDOUT)),
                Ok(Err(russh::Error::UnknownKey)) => return Err(unknown_key(&conn.host_key)),
                Ok(Err(e)) => return Err(other(e)),
                Ok(Ok(s)) => s,
            };
            let auth = if conn.auth == "key" || conn.auth == "own" {
                if conn.ssh_key.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        if conn.auth == "key" {
                            t!("la chiave di SynoFile non c'è ancora: creala e aggiungila ad authorized_keys sul server", "there is no SynoFile key yet: create it and add it to authorized_keys on the server")
                        } else {
                            t!("carica la chiave privata, o incollala", "load the private key, or paste it")
                        },
                    ));
                }
                let key = russh::keys::decode_secret_key(&conn.ssh_key, None).map_err(other)?;
                let hash = session.best_supported_rsa_hash().await.map_err(other)?.flatten();
                session.authenticate_publickey(&conn.user, PrivateKeyWithHashAlg::new(Arc::new(key), hash)).await
            } else {
                session.authenticate_password(&conn.user, &conn.password).await
            };
            if !auth.map_err(other)?.success() {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, t!("il server rifiuta l'accesso: utente, password o chiave errati", "the server refuses the login: wrong user name, password or key")));
            }
            let channel = session.channel_open_session().await.map_err(other)?;
            channel.request_subsystem(true, "sftp").await.map_err(other)?;
            let sftp = SftpSession::new_with_config(channel.into_stream(), limits()).await.map_err(map)?;
            sftp.set_timeout(TIMEOUT.as_secs());
            let home = sftp.canonicalize(".").await.map_or_else(|_| "/".into(), |p| p.to_string());
            Ok((session, sftp, home))
        });
        let (session, sftp, home) = result?;
        let host_key = seen.lock().unwrap().clone();
        Ok(Self { rt, sftp: Arc::new(sftp), link: Arc::new(session), host_key, home })
    }

    fn path(parts: &[String]) -> String {
        format!("/{}", parts.join("/"))
    }

    fn entry(name: String, a: &FileAttributes) -> Entry {
        let dir = a.is_dir();
        Entry {
            name,
            kind: if dir { 'd' } else if a.is_symlink() { 'l' } else { 'f' },
            size: if dir { 0 } else { a.size.unwrap_or(0) },
            mtime: a.mtime.unwrap_or(0) as i64,
            mode: a.permissions.unwrap_or(0o644) & 0o7777,
            link: false,
        }
    }

    fn exists(&self, path: &str) -> bool {
        self.rt.block_on(self.sftp.symlink_metadata(path)).is_ok()
    }
}

impl Fs for Sftp {
    fn list(&self, dir: &[String]) -> io::Result<Vec<Entry>> {
        let path = Self::path(dir);
        let items = self.rt.block_on(self.sftp.read_dir(path.clone())).map_err(map)?;
        let mut out = Vec::new();
        for item in items {
            // not UTF-8: shown with replacement characters
            let name = item.file_name().to_string();
            if !super::plain_name(&name) {
                continue;
            }
            let meta = item.metadata();
            let mut e = Self::entry(name.clone(), &meta);
            if e.kind == 'l' {
                // a link to a folder opens like one
                if let Ok(target) = self.rt.block_on(self.sftp.metadata(format!("{}/{}", path.trim_end_matches('/'), name))) {
                    e = Self::entry(name, &target);
                    e.link = true;
                }
            }
            out.push(e);
        }
        Ok(out)
    }

    fn stat(&self, path: &[String]) -> io::Result<Entry> {
        let meta = self.rt.block_on(self.sftp.metadata(Self::path(path))).map_err(map)?;
        Ok(Self::entry(path.last().cloned().unwrap_or_else(|| "/".into()), &meta))
    }

    fn reader(&self, path: &[String]) -> io::Result<Box<dyn Reader>> {
        let p = Self::path(path);
        let meta = self.rt.block_on(self.sftp.metadata(p.clone())).map_err(map)?;
        if meta.is_dir() {
            return Err(errno(libc::EISDIR));
        }
        let len = meta.size.unwrap_or(0);
        let file = self.rt.block_on(self.sftp.open(p.clone())).map_err(map)?;
        let mut r = SftpFile::new(self, file, len);
        r.mtime = meta.mtime.unwrap_or(0).into();
        // more handles only for a file worth reading ahead
        if len > BLOCK as u64 {
            for _ in 1..AHEAD {
                match self.rt.block_on(self.sftp.open(p.clone())) {
                    Ok(f) => r.spare.push(f),
                    Err(_) => break,
                }
            }
        }
        Ok(Box::new(r))
    }

    fn writer(&self, path: &[String], at: Option<u64>) -> io::Result<Box<dyn Writer>> {
        let p = Self::path(path);
        let file = match at {
            None => self.rt.block_on(self.sftp.create(p)).map_err(map)?,
            Some(n) => {
                let mut f = self.rt.block_on(self.sftp.open_with_flags(p, OpenFlags::WRITE)).map_err(map)?;
                self.rt.block_on(f.seek(SeekFrom::Start(n)))?;
                f
            }
        };
        let mut w = SftpFile::new(self, file, 0);
        w.pos = at.unwrap_or(0);
        Ok(Box::new(w))
    }

    fn mkdir(&self, path: &[String]) -> io::Result<()> {
        let p = Self::path(path);
        if self.exists(&p) {
            return Err(errno(libc::EEXIST));
        }
        self.rt.block_on(self.sftp.create_dir(p)).map_err(map)
    }

    fn rename(&self, from: &[String], to: &[String]) -> io::Result<()> {
        let to = Self::path(to);
        if self.exists(&to) {
            return Err(errno(libc::EEXIST));
        }
        self.rt.block_on(self.sftp.rename(Self::path(from), to)).map_err(map)
    }

    fn remove(&self, path: &[String], dir: bool) -> io::Result<()> {
        let p = Self::path(path);
        if dir {
            self.rt.block_on(self.sftp.remove_dir(p)).map_err(|e| {
                let e = map(e);
                // OpenSSH answers a plain failure for a folder that is not empty
                if e.kind() == io::ErrorKind::Other { errno(libc::ENOTEMPTY) } else { e }
            })
        } else {
            self.rt.block_on(self.sftp.remove_file(p)).map_err(map)
        }
    }

    fn space(&self, path: &[String]) -> Option<(u64, u64)> {
        let s = self.rt.block_on(self.sftp.fs_info(Self::path(path))).ok()??;
        // the server's numbers: never trusted to fit when multiplied
        Some((s.blocks_avail.saturating_mul(s.fragment_size), s.blocks.saturating_mul(s.fragment_size)))
    }

    fn is_link(&self, path: &[String]) -> bool {
        self.rt.block_on(self.sftp.symlink_metadata(Self::path(path))).is_ok_and(|a| a.is_symlink())
    }

    fn set_mtime(&self, path: &[String], mtime: i64) -> io::Result<()> {
        let mut attrs = FileAttributes::empty();
        attrs.mtime = Some(mtime.max(0) as u32);
        attrs.atime = Some(mtime.max(0) as u32);
        self.rt.block_on(self.sftp.set_metadata(Self::path(path), attrs)).map_err(map)
    }

    fn mode(&self, path: &[String]) -> io::Result<(u32, char)> {
        let a = self.rt.block_on(self.sftp.symlink_metadata(Self::path(path))).map_err(map)?;
        let mode = a.permissions.ok_or_else(|| errno(libc::EOPNOTSUPP))?;
        Ok((mode & 0o7777, Self::entry(String::new(), &a).kind))
    }

    fn set_mode(&self, path: &[String], mode: u32) -> io::Result<()> {
        let mut attrs = FileAttributes::empty();
        attrs.permissions = Some(mode & 0o7777);
        self.rt.block_on(self.sftp.set_metadata(Self::path(path), attrs)).map_err(map)
    }
}

type RFile = russh_sftp::client::fs::File;

/// Read ahead: blocks of this size, as many in flight as handles. The library
/// always asks for as much as the server gives at once (255 KiB for OpenSSH):
/// a block is a whole number of those, or the rest would be read twice.
const BLOCK: usize = 4 * 255 * 1024;
const AHEAD: usize = 6;

/// What the library may have in flight on one handle. It would read ahead by
/// itself, but the blocks above already do, and what it asked for past the end
/// of a block would be thrown away.
fn limits() -> Config {
    Config { max_concurrent_reads: 1, max_concurrent_writes: 8, max_write_packet_len: 256 * 1024, ..Config::default() }
}

struct SftpFile {
    rt: Arc<Runtime>,
    sftp: Arc<SftpSession>,
    link: Link,
    file: Option<RFile>,
    len: u64,
    /// reading: its date, in seconds
    mtime: i64,
    /// reading: more handles on the same file, each fetching its block
    spare: Vec<RFile>,
    pos: u64,
    ahead: Vec<u8>,
    ahead_at: u64,
}

impl SftpFile {
    fn new(on: &Sftp, file: RFile, len: u64) -> Self {
        Self { rt: Arc::clone(&on.rt), sftp: Arc::clone(&on.sftp), link: Arc::clone(&on.link), file: Some(file), len, mtime: 0, spare: Vec::new(), pos: 0, ahead: Vec::new(), ahead_at: 0 }
    }

    fn file(&mut self) -> io::Result<&mut RFile> {
        self.file.as_mut().ok_or_else(|| errno(libc::EBADF))
    }

    /// The next blocks from the position, one handle each, all at once.
    fn fetch(&mut self) -> io::Result<()> {
        let mut handles = std::mem::take(&mut self.spare);
        handles.insert(0, self.file.take().ok_or_else(|| errno(libc::EBADF))?);
        let left = self.len - self.pos;
        let blocks = (left.div_ceil(BLOCK as u64) as usize).clamp(1, handles.len());
        let start = self.pos;
        let len = self.len;
        let results = self.rt.block_on(async {
            let mut tasks = Vec::new();
            for (i, mut f) in handles.into_iter().enumerate() {
                let at = start + (i * BLOCK) as u64;
                let want = if i < blocks { (BLOCK as u64).min(len.saturating_sub(at)) as usize } else { 0 };
                tasks.push(tokio::spawn(async move {
                    let mut b = vec![0u8; want];
                    let mut got = 0;
                    let r: io::Result<()> = async {
                        if want > 0 {
                            f.seek(SeekFrom::Start(at)).await?;
                            while got < want {
                                let n = f.read(&mut b[got..]).await?;
                                if n == 0 {
                                    break;
                                }
                                got += n;
                            }
                        }
                        Ok(())
                    }
                    .await;
                    b.truncate(got);
                    (f, r.map(|()| b))
                }));
            }
            let mut out = Vec::new();
            for t in tasks {
                out.push(t.await.map_err(other));
            }
            out
        });
        self.ahead.clear();
        self.ahead_at = start;
        let mut failed = None;
        let mut short = false;
        for r in results {
            match r {
                Ok((f, data)) => {
                    if self.file.is_none() {
                        self.file = Some(f);
                    } else {
                        self.spare.push(f);
                    }
                    match data {
                        Ok(d) if !short => {
                            short = d.len() < BLOCK;
                            self.ahead.extend_from_slice(&d);
                        }
                        Ok(_) => {}
                        Err(e) => failed = failed.or(Some(e)),
                    }
                }
                Err(e) => failed = failed.or(Some(e)),
            }
        }
        if let Some(e) = failed {
            return Err(e);
        }
        if self.ahead.is_empty() {
            self.len = self.pos;
        }
        Ok(())
    }
}

impl Read for SftpFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.len {
            return Ok(0);
        }
        let have = self.pos >= self.ahead_at && self.pos < self.ahead_at + self.ahead.len() as u64;
        if !have {
            self.fetch()?;
            if self.ahead.is_empty() {
                return Ok(0);
            }
        }
        let from = (self.pos - self.ahead_at) as usize;
        let n = buf.len().min(self.ahead.len() - from);
        buf[..n].copy_from_slice(&self.ahead[from..from + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for SftpFile {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let to = match pos {
            SeekFrom::Start(n) => n as i64,
            SeekFrom::End(n) => self.len as i64 + n,
            SeekFrom::Current(n) => self.pos as i64 + n,
        };
        if to < 0 {
            return Err(errno(libc::EINVAL));
        }
        self.pos = to as u64;
        Ok(self.pos)
    }
}

impl Write for SftpFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let (rt, link) = (Arc::clone(&self.rt), Arc::clone(&self.link));
        let sftp = Arc::clone(&self.sftp);
        let f = self.file()?;
        sftp.set_timeout(WRITE_LIBRARY_LIMIT);
        let r = rt.block_on(watched(&link, WRITE_TIMEOUT, f.write(buf)));
        sftp.set_timeout(TIMEOUT.as_secs());
        if r.is_err() {
            // closing it properly would wait for the same answers again
            self.file = None;
        }
        r
    }
    fn flush(&mut self) -> io::Result<()> {
        let (rt, link) = (Arc::clone(&self.rt), Arc::clone(&self.link));
        let f = self.file()?;
        rt.block_on(watched(&link, 2 * WRITE_TIMEOUT, f.flush()))
    }
}

impl Reader for SftpFile {
    fn len(&self) -> u64 {
        self.len
    }
    fn modified(&self) -> i64 {
        self.mtime * 10_000_000
    }
}

impl Writer for SftpFile {
    fn finish(mut self: Box<Self>) -> io::Result<()> {
        let rt = Arc::clone(&self.rt);
        let mut f = self.file.take().ok_or_else(|| errno(libc::EBADF))?;
        rt.block_on(watched(&self.link, 2 * WRITE_TIMEOUT, async {
            f.flush().await?;
            f.shutdown().await
        }))
    }
}

impl Drop for SftpFile {
    fn drop(&mut self) {
        for mut f in self.file.take().into_iter().chain(std::mem::take(&mut self.spare)) {
            let _ = self.rt.block_on(watched(&self.link, TIMEOUT, f.shutdown()));
        }
    }
}

/// A new Ed25519 key, in OpenSSH's format.
pub fn new_key() -> io::Result<String> {
    let mut seed = super::random_bytes::<32>()?;
    let key = PrivateKey::from(russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&seed));
    seed.fill(0);
    Ok(key.to_openssh(LineEnding::LF).map_err(other)?.to_string())
}

/// A private key of the user's, opened with its passphrase: the key in
/// OpenSSH's format without one, and its type, fingerprint and comment.
pub fn import_key(text: &str, passphrase: Option<&str>) -> Result<(String, String), String> {
    let key = russh::keys::decode_secret_key(text, passphrase).map_err(|e| match e {
        russh::keys::Error::KeyIsEncrypted => t!("la chiave è protetta: scrivi la sua passphrase", "the key is protected: type its passphrase"),
        _ if passphrase.is_some() => t!("chiave privata non valida, o passphrase errata", "invalid private key, or wrong passphrase"),
        _ => t!("non è una chiave privata OpenSSH o PEM valida", "not a valid OpenSSH or PEM private key"),
    })?;
    let public = key.public_key();
    let comment = key.comment();
    let info = format!("{} {}{}", public.algorithm().as_str(), public.fingerprint(HashAlg::Sha256), if comment.is_empty() { String::new() } else { format!(" {comment}") });
    let private = key.to_openssh(LineEnding::LF).map_err(|e| e.to_string())?.to_string();
    Ok((private, info))
}

/// The line for the server's authorized_keys.
pub fn public_key(private: &str, comment: &str) -> io::Result<String> {
    let key = russh::keys::decode_secret_key(private, None).map_err(other)?;
    let mut public = key.public_key().clone();
    public.set_comment(comment);
    public.to_openssh().map_err(other)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_keys_only_where_they_are_pinned() {
        let check = |expected: &str, learn: bool| Check { expected: expected.into(), learn, seen: Arc::default() };
        assert!(check("SHA256:abc", false).accepts("SHA256:abc"));
        assert!(!check("SHA256:abc", true).accepts("SHA256:other"));
        // none remembered: taken only by a process that saves it
        assert!(check("", true).accepts("SHA256:abc"));
        assert!(!check("", false).accepts("SHA256:abc"));
        assert!(unknown_key("").to_string() != unknown_key("SHA256:abc").to_string());
    }

    #[test]
    fn makes_keys() {
        let k = new_key().unwrap();
        assert!(k.starts_with("-----BEGIN OPENSSH PRIVATE KEY-----"));
        let p = public_key(&k, "synofile-marco").unwrap();
        assert!(p.starts_with("ssh-ed25519 ") && p.ends_with(" synofile-marco"));
    }
}
