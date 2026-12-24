//! ESPHome's encryption: `Noise_NNpsk0_25519_ChaChaPoly_SHA256`, where both sides have the same key.
//!
//! What it has in common with others is in [`crate::noise`]. The frames are those of `aioesphomeapi`
//! (`_frame_helper/noise.py`) and ESPHome (`api_frame_helper_noise.cpp`).

use crate::noise::{dh_x25519, random_key32, CipherState, SymmetricState, AEAD_TAG};
use anyhow::{anyhow, bail, Context, Result};
use curve25519_dalek::montgomery::MontgomeryPoint;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::timeout;

pub const PROTOCOL: &str = "Noise_NNpsk0_25519_ChaChaPoly_SHA256";

/// Every frame begins with it, followed by its length.
const INDICATOR: u8 = 0x01;
const OK: u8 = 0x00;
const REJECTED: u8 = 0x01;
const PROLOGUE: &[u8] = b"NoiseAPIInit";
/// Before the other side has shown that it has the key, it can't send more than this at once.
const MOST_BEFORE: usize = 128;
/// The type of a message and its length.
const HEADER: usize = 4;
/// Nothing that Home Assistant sends is anywhere near that.
const MOST: usize = 32 * 1024;
/// Sending a message mustn't take longer.
const PATIENCE: Duration = Duration::from_secs(10);

/// The side that is connected to. Returns the second message and the keys of both directions, first
/// the one to receive with.
fn respond(
    key: &[u8; 32],
    prologue: &[u8],
    first: &[u8],
    private: [u8; 32],
) -> Result<(Vec<u8>, CipherState, CipherState)> {
    if first.len() != 32 + AEAD_TAG {
        bail!("the first message has a wrong length");
    }
    let mut state = SymmetricState::initialize(PROTOCOL.as_bytes());
    state.mix_hash(prologue);

    // -> psk, e
    state.mix_key_and_hash(key);
    let mut theirs = [0u8; 32];
    theirs.copy_from_slice(&first[..32]);
    state.mix_hash(&theirs);
    // Noise Rev 34 §9.2: with a shared key, every `e` also goes into the key.
    state.mix_key(&theirs);
    state.decrypt_and_hash(&first[32..])?;

    // <- e, ee
    let public = MontgomeryPoint::mul_base_clamped(private).to_bytes();
    state.mix_hash(&public);
    state.mix_key(&public);
    state.mix_key(&dh_x25519(&private, &theirs)?);
    let tag = state.encrypt_and_hash(&[])?;

    let (receive, send, _) = state.split();
    Ok(([&public, &tag[..]].concat(), receive, send))
}

/// Read this in a task of its own, because half a message is worth nothing.
pub struct NoiseReader<R> {
    reader: R,
    cipher: CipherState,
}

pub struct NoiseWriter<W> {
    writer: W,
    cipher: CipherState,
}

impl<R: AsyncRead + Unpin> NoiseReader<R> {
    /// The next message: what it is, and what is in it. `None` if the other side has hung up.
    pub async fn next(&mut self) -> Result<Option<(u16, Vec<u8>)>> {
        let mut header = [0u8; 3];
        match self.reader.read_exact(&mut header).await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let length = usize::from(u16::from_be_bytes([header[1], header[2]]));
        if header[0] != INDICATOR || !(AEAD_TAG + HEADER..=MOST).contains(&length) {
            bail!("a message with a wrong beginning");
        }
        let mut frame = vec![0u8; length];
        self.reader.read_exact(&mut frame).await?;
        let mut message = self.cipher.decrypt_with_ad(&[], &frame)?;
        let kind = u16::from_be_bytes([message[0], message[1]]);
        let length = usize::from(u16::from_be_bytes([message[2], message[3]]));
        message.drain(..HEADER);
        if length > message.len() {
            bail!("a message that is shorter than it says");
        }
        message.truncate(length);
        Ok(Some((kind, message)))
    }
}

impl<W: AsyncWrite + Unpin> NoiseWriter<W> {
    pub async fn send(&mut self, kind: u16, message: &[u8]) -> Result<()> {
        let length = u16::try_from(message.len()).context("too long for one message")?;
        let header = [kind.to_be_bytes(), length.to_be_bytes()].concat();
        let frame = self
            .cipher
            .encrypt_with_ad(&[], &[&header, message].concat())?;
        let sent = timeout(PATIENCE, write_frame(&mut self.writer, &frame)).await;
        sent.context("it doesn't read any more")?
    }
}

async fn write_frame(writer: &mut (impl AsyncWrite + Unpin), body: &[u8]) -> Result<()> {
    let length = u16::try_from(body.len()).context("too long for one message")?;
    // All at once, or it would go out in two packets.
    let mut frame = vec![INDICATOR];
    frame.extend(length.to_be_bytes());
    frame.extend(body);
    writer.write_all(&frame).await?;
    Ok(writer.flush().await?)
}

/// Home Assistant's library knows some of these texts and tells people what is wrong.
async fn reject(writer: &mut (impl AsyncWrite + Unpin), why: &str) {
    let _ = write_frame(writer, &[&[REJECTED], why.as_bytes()].concat()).await;
}

async fn read_frame(
    reader: &mut (impl AsyncRead + Unpin),
    writer: &mut (impl AsyncWrite + Unpin),
) -> Result<Vec<u8>> {
    let mut header = [0u8; 3];
    reader.read_exact(&mut header).await?;
    if header[0] != INDICATOR {
        // With exactly this, Home Assistant asks for the key.
        reject(writer, "Bad indicator byte").await;
        bail!("it didn't encrypt the connection");
    }
    let length = usize::from(u16::from_be_bytes([header[1], header[2]]));
    if length > MOST_BEFORE {
        reject(writer, "Bad handshake packet len").await;
        bail!("its greeting is too long");
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).await?;
    Ok(body)
}

/// Lets the other side in if it has the key. It gets to know the name and the MAC address before
/// that, which the speaker also tells everyone at home when it announces itself.
pub async fn accept<R, W>(
    mut reader: R,
    mut writer: W,
    key: &[u8; 32],
    name: &str,
    mac: &str,
) -> Result<(NoiseReader<R>, NoiseWriter<W>)>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let hello = read_frame(&mut reader, &mut writer).await?;
    let length = (hello.len() as u16).to_be_bytes();
    let prologue = [PROLOGUE, &length, &hello].concat();

    let mac = mac.replace(':', "").to_ascii_lowercase();
    let answer = format!("\x01{name}\0{mac}\0");
    write_frame(&mut writer, answer.as_bytes()).await?;

    let first = read_frame(&mut reader, &mut writer).await?;
    let Some((&OK, first)) = first.split_first() else {
        reject(&mut writer, "Bad handshake error byte").await;
        bail!("it has given up");
    };
    let (second, receive, send) = match respond(key, &prologue, first, random_key32()?) {
        Ok(done) => done,
        Err(_) => {
            // With exactly this, Home Assistant says that the key is wrong.
            reject(&mut writer, "Handshake MAC failure").await;
            return Err(anyhow!("it has a different key"));
        }
    };
    write_frame(&mut writer, &[&[OK], &second[..]].concat()).await?;
    let reader = NoiseReader {
        reader,
        cipher: receive,
    };
    let writer = NoiseWriter {
        writer,
        cipher: send,
    };
    Ok((reader, writer))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
    use tokio::net::{TcpListener, TcpStream};

    /// The side that connects.
    struct Initiator {
        state: SymmetricState,
        private: [u8; 32],
    }

    impl Initiator {
        fn new(key: &[u8; 32], prologue: &[u8], private: [u8; 32]) -> (Self, Vec<u8>) {
            let mut state = SymmetricState::initialize(PROTOCOL.as_bytes());
            state.mix_hash(prologue);
            state.mix_key_and_hash(key);
            let public = MontgomeryPoint::mul_base_clamped(private).to_bytes();
            state.mix_hash(&public);
            state.mix_key(&public);
            let tag = state.encrypt_and_hash(&[]).unwrap();
            (Self { state, private }, [&public, &tag[..]].concat())
        }

        fn finish(mut self, second: &[u8]) -> Result<(CipherState, CipherState)> {
            let theirs: [u8; 32] = second[..32].try_into().unwrap();
            self.state.mix_hash(&theirs);
            self.state.mix_key(&theirs);
            self.state.mix_key(&dh_x25519(&self.private, &theirs)?);
            self.state.decrypt_and_hash(&second[32..])?;
            let (send, receive, _) = self.state.split();
            Ok((send, receive))
        }
    }

    type Ends = (NoiseReader<OwnedReadHalf>, NoiseWriter<OwnedWriteHalf>);

    /// Connects like Home Assistant. Returns what the speaker says about itself, or why it refuses.
    pub async fn connect(stream: TcpStream, key: &[u8; 32]) -> Result<(Ends, String), String> {
        let (mut reader, mut writer) = stream.into_split();
        let mut unused = tokio::io::sink();
        write_frame(&mut writer, &[]).await.unwrap();
        let hello = read_frame(&mut reader, &mut unused).await.unwrap();
        let (us, first) = Initiator::new(key, b"NoiseAPIInit\0\0", random_key32().unwrap());
        let first = [&[OK], &first[..]].concat();
        write_frame(&mut writer, &first).await.unwrap();
        let answer = read_frame(&mut reader, &mut unused).await.unwrap();
        if answer[0] != OK {
            return Err(String::from_utf8_lossy(&answer[1..]).into());
        }
        let (send, receive) = us.finish(&answer[1..]).unwrap();
        let ends = (
            NoiseReader {
                reader,
                cipher: receive,
            },
            NoiseWriter {
                writer,
                cipher: send,
            },
        );
        Ok((ends, String::from_utf8(hello).unwrap()))
    }

    async fn pair() -> (TcpStream, TcpStream) {
        let door = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let there = TcpStream::connect(door.local_addr().unwrap());
        let (there, here) = tokio::join!(there, door.accept());
        (there.unwrap(), here.unwrap().0)
    }

    const KEY: [u8; 32] = [0x5A; 32];

    async fn let_in(here: TcpStream) -> Result<Ends> {
        let (reader, writer) = here.into_split();
        accept(reader, writer, &KEY, "invoke", "AA:BB:CC:DD:EE:FF").await
    }

    #[tokio::test]
    async fn who_has_the_key_gets_in() {
        let (there, here) = pair().await;
        let (them, us) = tokio::join!(connect(there, &KEY), let_in(here));
        let ((mut their_reader, mut their_writer), hello) = them.unwrap();
        let (mut reader, mut writer) = us.unwrap();
        assert_eq!(hello, "\x01invoke\0aabbccddeeff\0");
        their_writer.send(7, b"").await.unwrap();
        their_writer.send(106, &[9; 3_000]).await.unwrap();
        assert_eq!(reader.next().await.unwrap(), Some((7, vec![])));
        assert_eq!(reader.next().await.unwrap(), Some((106, vec![9; 3_000])));
        writer.send(8, b"x").await.unwrap();
        assert_eq!(their_reader.next().await.unwrap(), Some((8, b"x".to_vec())));
        drop((writer, reader));
        assert!(their_reader.next().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn nobody_else_gets_in_and_home_assistant_knows_why() {
        let (there, here) = pair().await;
        let (them, us) = tokio::join!(connect(there, &[0x77; 32]), let_in(here));
        assert_eq!(them.err().unwrap(), "Handshake MAC failure");
        assert!(us.is_err());

        for (bytes, answer) in [
            (&[0, 0, 1][..], "Bad indicator byte"),
            (&[1, 0xFF, 0xFF], "Bad handshake packet len"),
        ] {
            let (mut there, here) = pair().await;
            there.write_all(bytes).await.unwrap();
            assert!(let_in(here).await.is_err());
            let mut said = Vec::new();
            let _ = there.read_to_end(&mut said).await;
            assert_eq!(said[4..], *answer.as_bytes());
        }
    }

    #[tokio::test]
    async fn a_message_that_was_changed_ends_it() {
        for bad in [&[1, 0, 20][..], &[0, 0, 20], &[1, 0, 3], &[1, 0xFF, 0xFF]] {
            let (there, here) = pair().await;
            let (them, us) = tokio::join!(connect(there, &KEY), let_in(here));
            let ((_reader, mut writer), _) = them.unwrap();
            writer.writer.write_all(bad).await.unwrap();
            writer.writer.write_all(&[0; 20]).await.unwrap();
            assert!(us.unwrap().0.next().await.is_err());
        }
    }
}
