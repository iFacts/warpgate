//! The parts of TDS (MS-TDS) Warpgate has to read or write itself: packet
//! framing, PRELOGIN, LOGIN7 and the tokens of a login response. Everything
//! after login is relayed as-is.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

pub const PKT_SQL_BATCH: u8 = 0x01;
pub const PKT_RPC: u8 = 0x03;
pub const PKT_RESPONSE: u8 = 0x04;
pub const PKT_LOGIN7: u8 = 0x10;
pub const PKT_PRELOGIN: u8 = 0x12;

pub const STATUS_EOM: u8 = 0x01;
pub const HEADER_LEN: usize = 8;
/// Packet size in force until LOGINACK negotiates another
pub const DEFAULT_PACKET_SIZE: usize = 4096;
/// Largest message [`read_message`] buffers, so a peer that never sends EOM
/// can't grow it forever. Only login-phase messages go through it
const MAX_MESSAGE_LEN: usize = 64 * 1024;

pub const PRELOGIN_VERSION: u8 = 0x00;
pub const PRELOGIN_ENCRYPTION: u8 = 0x01;
pub const PRELOGIN_INSTOPT: u8 = 0x02;
pub const PRELOGIN_THREADID: u8 = 0x03;
pub const PRELOGIN_MARS: u8 = 0x04;
const PRELOGIN_TERMINATOR: u8 = 0xFF;

pub const ENCRYPT_ON: u8 = 0x01;
pub const ENCRYPT_NOT_SUP: u8 = 0x02;
pub const ENCRYPT_REQ: u8 = 0x03;

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

pub struct Packet {
    pub header: [u8; HEADER_LEN],
    pub payload: Vec<u8>,
}

impl Packet {
    pub const fn ty(&self) -> u8 {
        self.header[0]
    }

    pub const fn is_last(&self) -> bool {
        self.header[1] & STATUS_EOM != 0
    }
}

/// `Ok(None)` on a clean EOF before a header
pub async fn read_packet<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Option<Packet>> {
    let mut header = [0u8; HEADER_LEN];
    match r.read_exact(&mut header).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u16::from_be_bytes([header[2], header[3]]) as usize;
    if len < HEADER_LEN {
        return Err(invalid("TDS packet shorter than its header"));
    }
    let mut payload = vec![0u8; len - HEADER_LEN];
    r.read_exact(&mut payload).await?;
    Ok(Some(Packet { header, payload }))
}

/// Reads packets up to the end of a message. Returns its type and payload
pub async fn read_message<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Option<(u8, Vec<u8>)>> {
    let Some(first) = read_packet(r).await? else {
        return Ok(None);
    };
    let ty = first.ty();
    let mut last = first.is_last();
    let mut payload = first.payload;
    while !last {
        let packet = read_packet(r)
            .await?
            .ok_or_else(|| invalid("EOF inside a TDS message"))?;
        last = packet.is_last();
        payload.extend_from_slice(&packet.payload);
        if payload.len() > MAX_MESSAGE_LEN {
            return Err(invalid("TDS message too large"));
        }
    }
    Ok(Some((ty, payload)))
}

pub fn encode_message(ty: u8, payload: &[u8], packet_size: usize) -> Vec<u8> {
    let chunk = packet_size - HEADER_LEN;
    let chunks: Vec<&[u8]> = if payload.is_empty() {
        vec![&[]]
    } else {
        payload.chunks(chunk).collect()
    };
    let mut out = Vec::with_capacity(payload.len() + chunks.len() * HEADER_LEN);
    for (i, data) in chunks.iter().enumerate() {
        let status = if i + 1 == chunks.len() { STATUS_EOM } else { 0 };
        out.push(ty);
        out.push(status);
        out.extend_from_slice(&((data.len() + HEADER_LEN) as u16).to_be_bytes());
        out.extend_from_slice(&[0, 0]); // SPID
        out.push((i + 1) as u8); // PacketID, wraps
        out.push(0); // Window
        out.extend_from_slice(data);
    }
    out
}

pub async fn write_message<W: AsyncWrite + Unpin>(
    w: &mut W,
    ty: u8,
    payload: &[u8],
) -> io::Result<()> {
    w.write_all(&encode_message(ty, payload, DEFAULT_PACKET_SIZE))
        .await?;
    w.flush().await
}

pub fn parse_prelogin(data: &[u8]) -> io::Result<Vec<(u8, Vec<u8>)>> {
    let mut options = vec![];
    let mut pos = 0;
    loop {
        let token = *data.get(pos).ok_or_else(|| invalid("PRELOGIN truncated"))?;
        if token == PRELOGIN_TERMINATOR {
            return Ok(options);
        }
        let &[o0, o1, l0, l1] = data
            .get(pos + 1..)
            .and_then(<[u8]>::first_chunk)
            .ok_or_else(|| invalid("PRELOGIN truncated"))?;
        let offset = u16::from_be_bytes([o0, o1]) as usize;
        let len = u16::from_be_bytes([l0, l1]) as usize;
        let value = data
            .get(offset..offset + len)
            .ok_or_else(|| invalid("PRELOGIN option out of bounds"))?;
        options.push((token, value.to_vec()));
        pos += 5;
    }
}

pub fn encode_prelogin(options: &[(u8, Vec<u8>)]) -> Vec<u8> {
    let mut offset = options.len() * 5 + 1;
    let mut head = vec![];
    let mut body = vec![];
    for (token, value) in options {
        head.push(*token);
        head.extend_from_slice(&(offset as u16).to_be_bytes());
        head.extend_from_slice(&(value.len() as u16).to_be_bytes());
        body.extend_from_slice(value);
        offset += value.len();
    }
    head.push(PRELOGIN_TERMINATOR);
    head.extend(body);
    head
}

pub fn prelogin_option(options: &[(u8, Vec<u8>)], token: u8) -> Option<&[u8]> {
    options
        .iter()
        .find(|(t, _)| *t == token)
        .map(|(_, v)| v.as_slice())
}

/// LOGIN7 offset/length pairs (MS-TDS 2.2.6.4), by their place in the
/// fixed header. `true` when the length counts UTF-16 characters, not bytes
const FIELDS: [(usize, bool); 12] = [
    (36, true),  // HostName
    (40, true),  // UserName
    (44, true),  // Password
    (48, true),  // AppName
    (52, true),  // ServerName
    (56, false), // Extension: a DWORD offset to the FeatureExt block
    (60, true),  // CltIntName
    (64, true),  // Language
    (68, true),  // Database
    (78, false), // SSPI
    (82, true),  // AtchDBFile
    (86, true),  // ChangePassword
];
const F_USERNAME: usize = 1;
const F_PASSWORD: usize = 2;
const F_SERVERNAME: usize = 4;
const F_EXTENSION: usize = 5;
const F_DATABASE: usize = 8;
const F_SSPI: usize = 9;
/// Fixed part of LOGIN7 from TDS 7.2 on
const LOGIN7_FIXED_LEN: usize = 94;
const F_INT_SECURITY: u8 = 0x80;

pub struct Login7 {
    raw: Vec<u8>,
}

fn u16_at(b: &[u8], at: usize) -> Option<usize> {
    Some(u16::from_le_bytes(*b.get(at..)?.first_chunk()?) as usize)
}

fn u32_at(b: &[u8], at: usize) -> Option<usize> {
    Some(u32::from_le_bytes(*b.get(at..)?.first_chunk()?) as usize)
}

/// Overwrites `out` at `at`. Only called on bytes already written
fn put(out: &mut [u8], at: usize, bytes: &[u8]) {
    if let Some(dst) = out.get_mut(at..at + bytes.len()) {
        dst.copy_from_slice(bytes);
    }
}

fn utf16(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

fn from_utf16(b: &[u8]) -> String {
    let units: Vec<u16> = b
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    String::from_utf16_lossy(&units)
}

/// LOGIN7 password obfuscation: swap the nibbles of each byte, then XOR 0xA5.
/// Its own inverse is XOR then swap
fn obfuscate(b: &[u8]) -> Vec<u8> {
    b.iter().map(|x| x.rotate_left(4) ^ 0xA5).collect()
}

fn deobfuscate(b: &[u8]) -> Vec<u8> {
    b.iter().map(|x| (x ^ 0xA5).rotate_left(4)).collect()
}

impl Login7 {
    pub fn parse(raw: Vec<u8>) -> io::Result<Self> {
        if raw.len() < LOGIN7_FIXED_LEN {
            return Err(invalid("LOGIN7 too short (TDS < 7.2?)"));
        }
        let this = Self { raw };
        if (0..FIELDS.len()).any(|i| this.checked_field(i).is_none()) {
            return Err(invalid("LOGIN7 field out of bounds"));
        }
        if this.feature_ext().is_none() && this.has_extension() {
            return Err(invalid("LOGIN7 FeatureExt out of bounds"));
        }
        Ok(this)
    }

    fn checked_field(&self, field: usize) -> Option<&[u8]> {
        let &(at, chars) = FIELDS.get(field)?;
        let ib = u16_at(&self.raw, at)?;
        let len = u16_at(&self.raw, at + 2)?;
        self.raw.get(ib..ib + if chars { len * 2 } else { len })
    }

    /// Empty only if out of bounds, which [`Self::parse`] ruled out
    fn field(&self, field: usize) -> &[u8] {
        self.checked_field(field).unwrap_or_default()
    }

    pub fn username(&self) -> String {
        from_utf16(self.field(F_USERNAME))
    }

    pub fn password(&self) -> String {
        from_utf16(&deobfuscate(self.field(F_PASSWORD)))
    }

    pub fn database(&self) -> String {
        from_utf16(self.field(F_DATABASE))
    }

    /// Windows/Kerberos login, which carries no password Warpgate can check
    pub fn uses_integrated_auth(&self) -> bool {
        self.raw.get(25).is_some_and(|f| f & F_INT_SECURITY != 0) || !self.field(F_SSPI).is_empty()
    }

    fn has_extension(&self) -> bool {
        self.field(F_EXTENSION).len() == 4
    }

    /// The FeatureExt block, up to and including its terminator
    fn feature_ext(&self) -> Option<&[u8]> {
        let ext = self.field(F_EXTENSION);
        if ext.len() != 4 {
            return None;
        }
        let start = u32_at(ext, 0)?;
        let mut pos = start;
        loop {
            match *self.raw.get(pos)? {
                0xFF => return self.raw.get(start..=pos),
                _ => pos += 5 + u32_at(&self.raw, pos + 1)?,
            }
        }
    }

    /// A copy that logs `username` on with `password`, with any FeatureExt
    /// block (session recovery, UTF-8, ...) carried over
    pub fn rewrite(
        &self,
        username: &str,
        password: &str,
        database: Option<&str>,
        server_name: &str,
    ) -> Vec<u8> {
        let mut out = self
            .raw
            .get(..LOGIN7_FIXED_LEN)
            .unwrap_or_default()
            .to_vec();
        let mut ext_slot = None;
        for (i, (at, chars)) in FIELDS.iter().enumerate() {
            let value = match i {
                F_USERNAME => utf16(username),
                F_PASSWORD => obfuscate(&utf16(password)),
                F_SERVERNAME => utf16(server_name),
                F_DATABASE => database.map_or_else(|| self.field(i).to_vec(), utf16),
                _ => self.field(i).to_vec(),
            };
            if i == F_EXTENSION && value.len() == 4 {
                ext_slot = Some(out.len());
            }
            let len = if *chars { value.len() / 2 } else { value.len() };
            let ib = out.len() as u16;
            put(&mut out, *at, &ib.to_le_bytes());
            put(&mut out, *at + 2, &(len as u16).to_le_bytes());
            out.extend(value);
        }
        if let (Some(slot), Some(ext)) = (ext_slot, self.feature_ext()) {
            let start = out.len() as u32;
            put(&mut out, slot, &start.to_le_bytes());
            out.extend_from_slice(ext);
        }
        let total = out.len() as u32;
        put(&mut out, 0, &total.to_le_bytes());
        out
    }
}

pub const TOKEN_ERROR: u8 = 0xAA;
const TOKEN_INFO: u8 = 0xAB;
const TOKEN_LOGINACK: u8 = 0xAD;
const TOKEN_FEATUREEXTACK: u8 = 0xAE;
const TOKEN_ENVCHANGE: u8 = 0xE3;
const TOKEN_SSPI: u8 = 0xED;
const TOKEN_FEDAUTHINFO: u8 = 0xEE;
const TOKEN_DONE: u8 = 0xFD;
const TOKEN_DONEPROC: u8 = 0xFE;
const TOKEN_DONEINPROC: u8 = 0xFF;

/// `Ok(())` if a login response carries LOGINACK, else the server's first
/// error message
pub fn check_login_response(data: &[u8]) -> Result<(), String> {
    let mut pos = 0;
    let mut error = None;
    let truncated = || "truncated login response".to_owned();
    while let Some(&token) = data.get(pos) {
        pos += 1;
        match token {
            TOKEN_LOGINACK => return Ok(()),
            TOKEN_ERROR | TOKEN_INFO | TOKEN_ENVCHANGE | TOKEN_SSPI => {
                let len = u16_at(data, pos).ok_or_else(truncated)?;
                let body = data.get(pos + 2..pos + 2 + len).ok_or_else(truncated)?;
                if token == TOKEN_ERROR && error.is_none() {
                    error = u16_at(body, 6)
                        .and_then(|chars| body.get(8..8 + chars * 2))
                        .map(from_utf16);
                }
                pos += 2 + len;
            }
            TOKEN_FEDAUTHINFO => {
                pos += 4 + u32_at(data, pos).ok_or_else(truncated)?;
            }
            TOKEN_FEATUREEXTACK => loop {
                match *data.get(pos).ok_or_else(truncated)? {
                    0xFF => {
                        pos += 1;
                        break;
                    }
                    _ => pos += 5 + u32_at(data, pos + 1).ok_or_else(truncated)?,
                }
            },
            TOKEN_DONE | TOKEN_DONEPROC | TOKEN_DONEINPROC => pos += 12,
            other => return Err(format!("unexpected token 0x{other:02x} in login response")),
        }
    }
    Err(error.unwrap_or_else(|| "login response without LOGINACK".into()))
}

/// A response with one ERROR token and a DONE carrying the error flag
pub fn error_response(number: i32, class: u8, message: &str) -> Vec<u8> {
    let mut body = vec![];
    body.extend_from_slice(&number.to_le_bytes());
    body.push(1); // State
    body.push(class);
    let text = utf16(message);
    body.extend_from_slice(&((text.len() / 2) as u16).to_le_bytes());
    body.extend(text);
    let server = utf16("Warpgate");
    body.push((server.len() / 2) as u8);
    body.extend(server);
    body.push(0); // ProcName
    body.extend_from_slice(&0i32.to_le_bytes()); // LineNumber

    let mut out = vec![TOKEN_ERROR];
    out.extend_from_slice(&(body.len() as u16).to_le_bytes());
    out.extend(body);
    out.push(TOKEN_DONE);
    out.extend_from_slice(&0x0002u16.to_le_bytes()); // DONE_ERROR
    out.extend_from_slice(&0u16.to_le_bytes()); // CurCmd
    out.extend_from_slice(&0u64.to_le_bytes()); // DoneRowCount
    out
}

/// Text of an SQL batch message: the ALL_HEADERS block, then UTF-16
pub fn sql_batch_text(payload: &[u8]) -> Option<String> {
    let headers = u32_at(payload, 0)?;
    Some(from_utf16(payload.get(headers..)?))
}

/// Before TDS 8, TLS runs inside TDS: handshake records travel in PRELOGIN
/// packets, and only once it is done do records go straight on the socket.
/// Wrap the socket in this, run the handshake, then [`Self::handshake_done`]
pub struct PreloginTlsWrapper<S> {
    inner: S,
    handshaking: bool,
    read_remaining: usize,
    header: [u8; HEADER_LEN],
    header_read: usize,
    /// Raw TLS bytes read while looking for a packet header
    raw_prefix: Vec<u8>,
    write_buf: Vec<u8>,
    out: Vec<u8>,
    out_pos: usize,
}

impl<S> PreloginTlsWrapper<S> {
    pub const fn new(inner: S) -> Self {
        Self {
            inner,
            handshaking: true,
            read_remaining: 0,
            header: [0; HEADER_LEN],
            header_read: 0,
            raw_prefix: vec![],
            write_buf: vec![],
            out: vec![],
            out_pos: 0,
        }
    }

    pub const fn handshake_done(&mut self) {
        self.handshaking = false;
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for PreloginTlsWrapper<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if !this.handshaking {
            if !this.raw_prefix.is_empty() {
                let n = this.raw_prefix.len().min(buf.remaining());
                let rest = this.raw_prefix.split_off(n);
                buf.put_slice(&std::mem::replace(&mut this.raw_prefix, rest));
                return Poll::Ready(Ok(()));
            }
            return Pin::new(&mut this.inner).poll_read(cx, buf);
        }
        // Read packet by packet, never past the current one: what follows the
        // last handshake packet is already raw TLS
        while this.read_remaining == 0 {
            // header_read < HEADER_LEN here: it resets once the header is full
            let mut header =
                ReadBuf::new(this.header.get_mut(this.header_read..).unwrap_or_default());
            ready!(Pin::new(&mut this.inner).poll_read(cx, &mut header))?;
            let n = header.filled().len();
            if n == 0 {
                return Poll::Ready(Ok(()));
            }
            this.header_read += n;
            // Under TLS 1.3 the client is done first and sends its last flight
            // raw. A TLS record, not a PRELOGIN packet, means the peer switched
            if this.header[0] != PKT_PRELOGIN {
                this.handshaking = false;
                this.raw_prefix = this
                    .header
                    .get(..this.header_read)
                    .unwrap_or_default()
                    .to_vec();
                return Pin::new(this).poll_read(cx, buf);
            }
            if this.header_read == HEADER_LEN {
                this.header_read = 0;
                let len = u16::from_be_bytes([this.header[2], this.header[3]]) as usize;
                this.read_remaining = len.saturating_sub(HEADER_LEN);
            }
        }
        let mut tmp = vec![0u8; this.read_remaining.min(buf.remaining())];
        let mut chunk = ReadBuf::new(&mut tmp);
        ready!(Pin::new(&mut this.inner).poll_read(cx, &mut chunk))?;
        this.read_remaining -= chunk.filled().len();
        buf.put_slice(chunk.filled());
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PreloginTlsWrapper<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if !this.handshaking {
            // Handshake bytes still buffered go out first, wrapped
            if !this.write_buf.is_empty() || !this.out.is_empty() {
                ready!(Pin::new(&mut *this).poll_flush(cx))?;
            }
            return Pin::new(&mut this.inner).poll_write(cx, buf);
        }
        this.write_buf.extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.out.is_empty() && !this.write_buf.is_empty() {
            this.out = encode_message(PKT_PRELOGIN, &this.write_buf, DEFAULT_PACKET_SIZE);
            this.write_buf.clear();
        }
        while this.out_pos < this.out.len() {
            let rest = this.out.get(this.out_pos..).unwrap_or_default();
            let n = ready!(Pin::new(&mut this.inner).poll_write(cx, rest))?;
            if n == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            this.out_pos += n;
        }
        this.out.clear();
        this.out_pos = 0;
        Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests {
    use std::sync::Arc;

    use tokio_rustls::rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName};
    use tokio_rustls::rustls::{
        ClientConfig, RootCertStore, ServerConfig, SupportedProtocolVersion, version,
    };
    use tokio_rustls::{TlsAcceptor, TlsConnector};
    use warpgate_tls::TlsCryptoLevel;

    use super::*;

    /// A LOGIN7 as a client builds it, with a FeatureExt block at the end
    fn sample_login() -> Vec<u8> {
        let mut raw = vec![0u8; LOGIN7_FIXED_LEN];
        raw[4..8].copy_from_slice(&0x7400_0004u32.to_le_bytes());
        raw[8..12].copy_from_slice(&4096u32.to_le_bytes());
        raw[27] = 0x10; // fExtension
        let values: [Vec<u8>; 12] = [
            utf16("laptop"),
            utf16("alice#db1"),
            obfuscate(&utf16("hunter2")),
            utf16("sqlcmd"),
            utf16("warpgate"),
            vec![0; 4],
            utf16("ODBC"),
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
        ];
        let mut ext_slot = 0;
        for (i, ((at, chars), value)) in FIELDS.iter().zip(values).enumerate() {
            if i == F_EXTENSION {
                ext_slot = raw.len();
            }
            let len = if *chars { value.len() / 2 } else { value.len() };
            let ib = raw.len() as u16;
            raw[*at..*at + 2].copy_from_slice(&ib.to_le_bytes());
            raw[*at + 2..*at + 4].copy_from_slice(&(len as u16).to_le_bytes());
            raw.extend(value);
        }
        let start = raw.len() as u32;
        raw[ext_slot..ext_slot + 4].copy_from_slice(&start.to_le_bytes());
        raw.extend([0x0A, 1, 0, 0, 0, 0x01, 0xFF]); // UTF8_SUPPORT
        let total = raw.len() as u32;
        raw[..4].copy_from_slice(&total.to_le_bytes());
        raw
    }

    #[test]
    fn login7_reads_credentials() {
        let login = Login7::parse(sample_login()).unwrap();
        assert_eq!(login.username(), "alice#db1");
        assert_eq!(login.password(), "hunter2");
        assert_eq!(login.database(), "");
        assert!(!login.uses_integrated_auth());
    }

    #[test]
    fn login7_rewrite_swaps_credentials_and_keeps_features() {
        let login = Login7::parse(sample_login()).unwrap();
        let rewritten = Login7::parse(login.rewrite("sa", "s3cret", Some("master"), "db")).unwrap();
        assert_eq!(rewritten.username(), "sa");
        assert_eq!(rewritten.password(), "s3cret");
        assert_eq!(rewritten.database(), "master");
        assert_eq!(rewritten.feature_ext(), login.feature_ext());
        assert_eq!(from_utf16(rewritten.field(3)), "sqlcmd");
        assert_eq!(u32_at(&rewritten.raw, 0), Some(rewritten.raw.len()));
    }

    #[test]
    fn prelogin_round_trips() {
        let options = vec![
            (PRELOGIN_VERSION, vec![16, 0, 0, 0, 0, 0]),
            (PRELOGIN_ENCRYPTION, vec![ENCRYPT_ON]),
            (PRELOGIN_MARS, vec![0]),
        ];
        assert_eq!(parse_prelogin(&encode_prelogin(&options)).unwrap(), options);
    }

    #[test]
    fn login_response_needs_loginack() {
        let denied = error_response(18456, 14, "Login failed");
        assert_eq!(check_login_response(&denied), Err("Login failed".into()));
        let mut ok = vec![TOKEN_ENVCHANGE, 1, 0, 0, TOKEN_LOGINACK];
        ok.extend([0; 3]);
        assert_eq!(check_login_response(&ok), Ok(()));
    }

    #[test]
    fn messages_split_at_packet_size() {
        let out = encode_message(PKT_RESPONSE, &[7; 10], 12);
        assert_eq!(out.len(), 3 * HEADER_LEN + 10);
        assert_eq!(out[1], 0);
        assert_eq!(out[2 * 12 + 1], STATUS_EOM);
    }

    #[tokio::test]
    async fn read_message_refuses_oversized_messages() {
        let fits = encode_message(PKT_LOGIN7, &vec![0; MAX_MESSAGE_LEN], DEFAULT_PACKET_SIZE);
        assert!(read_message(&mut fits.as_slice()).await.unwrap().is_some());
        let too_big = encode_message(
            PKT_LOGIN7,
            &vec![0; MAX_MESSAGE_LEN + 1],
            DEFAULT_PACKET_SIZE,
        );
        let err = read_message(&mut too_big.as_slice()).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    fn tls_pair(version: &'static SupportedProtocolVersion) -> (TlsAcceptor, TlsConnector) {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let cert_der = CertificateDer::from(cert.cert.der().to_vec());
        let key = PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
        let provider = TlsCryptoLevel::Normal.crypto_provider();
        let server = ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[version])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der.clone()], key.into())
            .unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(cert_der).unwrap();
        let client = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[version])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        (
            TlsAcceptor::from(Arc::new(server)),
            TlsConnector::from(Arc::new(client)),
        )
    }

    async fn tls_through_wrappers(version: &'static SupportedProtocolVersion) {
        let (acceptor, connector) = tls_pair(version);
        let (client, server) = tokio::io::duplex(1 << 16);
        let server = async {
            let mut tls = acceptor
                .accept(PreloginTlsWrapper::new(server))
                .await
                .unwrap();
            tls.get_mut().0.handshake_done();
            let mut buf = [0; 4];
            tls.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"ping");
            tls.write_all(b"pong").await.unwrap();
            tls.flush().await.unwrap();
        };
        let client = async {
            let name = ServerName::try_from("localhost").unwrap();
            let mut tls = connector
                .connect(name, PreloginTlsWrapper::new(client))
                .await
                .unwrap();
            tls.get_mut().0.handshake_done();
            tls.write_all(b"ping").await.unwrap();
            tls.flush().await.unwrap();
            let mut buf = [0; 4];
            tls.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"pong");
        };
        tokio::join!(server, client);
    }

    #[tokio::test]
    async fn prelogin_tls_wrapper_tls12() {
        tls_through_wrappers(&version::TLS12).await;
    }

    #[tokio::test]
    async fn prelogin_tls_wrapper_tls13() {
        tls_through_wrappers(&version::TLS13).await;
    }

    #[tokio::test]
    async fn prelogin_tls_wrapper_frames_client_hello() {
        let (_, connector) = tls_pair(&version::TLS13);
        let (client, mut server) = tokio::io::duplex(1 << 16);
        let name = ServerName::try_from("localhost").unwrap();
        let connect = connector.connect(name, PreloginTlsWrapper::new(client));
        let message = tokio::select! {
            m = read_message(&mut server) => m.unwrap(),
            _ = connect => None,
        };
        let (ty, payload) = message.unwrap();
        assert_eq!(ty, PKT_PRELOGIN);
        assert_eq!(payload[0], 0x16); // TLS handshake record
        assert_eq!(payload[5], 0x01); // ClientHello
    }
}
