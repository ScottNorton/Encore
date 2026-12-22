//! Passwords, their hashes, and root's line in `/etc/shadow`. No file access here.

use rand::RngCore;
use sha_crypt::{sha512_crypt_b64, Sha512Params, ROUNDS_DEFAULT};

/// Hash of the password every speaker used to share, as the firmware build writes it into
/// the rootfs (`set_root_password` in `scripts/build/build_firmware.sh`).
pub const SHARED_HASH: &str = "$6$E0tZksKNC.U7Fond$b46C4HIgD3NTVgGJT4pSBeWkk8twlsyWf538.sYTNcZeK8lzWIJpI2nGZc/HA2gZdaJsw0HRp0Mv0El5.a4nn.";
const SHARED_PASSWORD: &str = "ridiculous";

const SHORTEST: usize = 10;
/// Dropbear refuses passwords over 100 characters. This stays clear of that.
const LONGEST: usize = 64;

const SALT_LEN: usize = 16;
const DIGEST_LEN: usize = 86;
/// The characters crypt(3) uses. There are 64, so six random bits pick one evenly.
const CRYPT_CHARS: &[u8; 64] = b"./0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// A password someone wants to set. Deliberately not `Debug`, so it can't reach a log.
pub struct Password(String);

impl Password {
    pub fn new(text: &str) -> Result<Self, &'static str> {
        if !text.bytes().all(|b| (b' '..=b'~').contains(&b)) {
            return Err(
                "Use only English letters, digits, spaces and common symbols. \
                 Other characters can arrive differently over SSH",
            );
        }
        if text.len() < SHORTEST {
            return Err("At least 10 characters");
        }
        if text.len() > LONGEST {
            return Err("At most 64 characters");
        }
        if text.trim().eq_ignore_ascii_case(SHARED_PASSWORD) {
            return Err("That is the default password");
        }
        Ok(Self(text.to_string()))
    }
}

/// A SHA-512 crypt hash with the default number of rounds. Can only hold a valid one, so it
/// never contains a colon or a line break. Not `Debug` either.
#[derive(Clone, PartialEq)]
pub struct Hash(String);

impl Hash {
    pub fn of(password: &Password) -> anyhow::Result<Self> {
        let mut random = [0u8; SALT_LEN];
        rand::rngs::OsRng
            .try_fill_bytes(&mut random)
            .map_err(|e| anyhow::anyhow!("no random numbers for the salt: {e}"))?;
        let salt = random.map(|b| CRYPT_CHARS[usize::from(b & 63)] as char);
        Self::with_salt(password, &String::from_iter(salt))
    }

    fn with_salt(password: &Password, salt: &str) -> anyhow::Result<Self> {
        let params = Sha512Params::new(ROUNDS_DEFAULT)
            .map_err(|e| anyhow::anyhow!("hash parameters: {e:?}"))?;
        let digest = sha512_crypt_b64(password.0.as_bytes(), salt.as_bytes(), &params)
            .map_err(|e| anyhow::anyhow!("hash the password: {e:?}"))?;
        Self::parse(&format!("$6${salt}${digest}"))
            .ok_or_else(|| anyhow::anyhow!("the new hash has an unexpected form"))
    }

    /// The same check as in `rootfs/sbin/ssh_access.sh`.
    pub fn parse(text: &str) -> Option<Self> {
        let (salt, digest) = text.strip_prefix("$6$")?.split_once('$')?;
        let valid = |s: &str, len| s.len() == len && s.bytes().all(|b| CRYPT_CHARS.contains(&b));
        (valid(salt, SALT_LEN) && valid(digest, DIGEST_LEN)).then(|| Self(text.to_string()))
    }
}

/// What a speaker of its own stores: a password, or that nobody can log in.
#[derive(Clone, PartialEq)]
pub enum Stored {
    Password(Hash),
    Closed,
}

impl Stored {
    /// Read the stored file. The whole content has to be one valid line.
    pub fn parse(content: &str) -> Option<Self> {
        match content.strip_suffix('\n')? {
            "closed" => Some(Self::Closed),
            line => Hash::parse(line).map(Self::Password),
        }
    }

    pub fn to_file(&self) -> String {
        match self {
            Self::Password(hash) => format!("{}\n", hash.0),
            Self::Closed => "closed\n".to_string(),
        }
    }

    /// Root's password field. `*` matches no password. It must never be empty: Dropbear runs
    /// with `-B`, which lets an empty field in without a password.
    pub fn field(&self) -> &str {
        match self {
            Self::Password(hash) => &hash.0,
            Self::Closed => "*",
        }
    }
}

/// Root's password field in a shadow file. `None` unless root has exactly one line.
pub fn root_field(shadow: &str) -> Option<&str> {
    let mut lines = shadow.lines().filter_map(|l| l.strip_prefix("root:"));
    let line = lines.next()?;
    if lines.next().is_some() {
        return None;
    }
    line.split(':').next()
}

/// The shadow file with root's password field replaced and everything else unchanged.
pub fn with_root(shadow: &str, stored: &Stored) -> Option<String> {
    root_field(shadow)?;
    let mut out = String::with_capacity(shadow.len() + 128);
    for line in shadow.lines() {
        match line.strip_prefix("root:") {
            Some(rest) => {
                let (_, after) = rest.split_once(':')?;
                out.push_str(&format!("root:{}:{after}", stored.field()));
            }
            None => out.push_str(line),
        }
        out.push('\n');
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHADOW: &str = "root:$6$old:16000:0:99999:7:::\ndaemon:*:16000:0:99999:7:::\nmessagebus:!:16000:0:99999:7:::\n";

    fn refused(text: &str) -> bool {
        Password::new(text).is_err()
    }

    fn hash(text: &str) -> Hash {
        Hash::of(&Password::new(text).ok().unwrap()).unwrap()
    }

    #[test]
    fn refuses_what_could_break_out_of_the_line_or_lock_the_owner_out() {
        for bad in [
            "",
            "short",
            "ridiculous",
            " Ridiculous",
            "ten chars\n",
            "ten\0characters",
            "ten\tcharacters",
            "ten\x7fcharacters",
            "ten\u{85}characters",
            "zehn Zeichen \u{fc}ber",
        ] {
            assert!(refused(bad), "{bad:?}");
        }
        assert!(refused(&"a".repeat(65)));
        assert!(!refused(&"a".repeat(64)));
        assert!(!refused("root:*:0:0 $6$ 'x' \"y\" \\n"));
    }

    #[test]
    fn hashes_like_crypt() {
        // The shared password's hash was made by another program, so this checks the format.
        let salt = SHARED_HASH.split('$').nth(2).unwrap();
        let made = Hash::with_salt(&Password(SHARED_PASSWORD.into()), salt).unwrap();
        assert!(made.0 == SHARED_HASH);
    }

    #[test]
    fn the_shared_hash_is_the_one_the_build_installs() {
        let build = include_str!("../../../../../scripts/build/build_firmware.sh");
        assert!(build.contains(SHARED_HASH));
    }

    #[test]
    fn salts_differ() {
        assert!(hash("the same password") != hash("the same password"));
    }

    #[test]
    fn a_password_cannot_add_a_field_or_a_line() {
        let stored = Stored::Password(hash("root:*:0:0:::: evil:x"));
        let new = with_root(SHADOW, &stored).unwrap();
        assert_eq!(new.lines().count(), SHADOW.lines().count());
        for (new, old) in new.lines().zip(SHADOW.lines()) {
            assert_eq!(new.matches(':').count(), old.matches(':').count());
        }
        assert_eq!(
            new.split_once('\n').unwrap().1,
            SHADOW.split_once('\n').unwrap().1
        );
        assert!(root_field(&new) == Some(stored.field()));
    }

    #[test]
    fn closing_never_leaves_an_empty_field() {
        let new = with_root(SHADOW, &Stored::Closed).unwrap();
        assert!(new.starts_with("root:*:16000:"));
    }

    #[test]
    fn needs_exactly_one_root_line() {
        for bad in [
            "",
            "daemon:*:1::::::\n",
            "root:a:1::::::\nroot:b:1::::::\n",
            "root:a",
        ] {
            assert!(with_root(bad, &Stored::Closed).is_none(), "{bad:?}");
        }
        assert_eq!(root_field("rooter:x:1\nroot:y:1\n"), Some("y"));
    }

    #[test]
    fn stored_files_survive_a_round_trip() {
        for stored in [Stored::Closed, Stored::Password(hash("a good password"))] {
            assert!(Stored::parse(&stored.to_file()) == Some(stored));
        }
    }

    #[test]
    fn damaged_files_are_not_accepted() {
        let good = Stored::Password(hash("a good password")).to_file();
        let mut bad = vec![
            String::new(),
            "\n".into(),
            "closed".into(),
            "closed\nclosed\n".into(),
            "$6$$\n".into(),
            format!("junk\n{good}"),
            format!("{good}junk\n"),
            format!(" {good}"),
            good.replace("$6$", "$1$"),
            good.replace('\n', ":\n"),
        ];
        // Cut off anywhere, as after a power cut.
        bad.extend((0..good.len()).map(|n| good[..n].to_string()));
        for bad in bad {
            assert!(Stored::parse(&bad).is_none(), "{} bytes", bad.len());
        }
    }
}
