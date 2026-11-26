//! Drime Vault cryptography (see PROTOCOL.md).
//!
//! Content: rclone crypt format (XSalsa20-Poly1305 secretbox, 64 KiB blocks).
//! Keys: scrypt(password, salt, N=16384, r=8, p=1) -> dataKey | nameKey | nameTweak.
//! Names: EME(AES-256) with zero padding and RFC 4648 base32 (lowercase, unpadded).

use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit};
use aes::Aes256;
use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use crypto_secretbox::aead::Aead;
use crypto_secretbox::XSalsa20Poly1305;
use rand::RngCore;
use zeroize::Zeroize;

pub const MAGIC: &[u8; 8] = b"RCLONE\0\0";
pub const NONCE_SIZE: usize = 24;
pub const HEADER_SIZE: usize = 8 + NONCE_SIZE;
pub const BLOCK: usize = 64 * 1024;
pub const MAC: usize = 16;
pub const ENC_BLOCK: usize = BLOCK + MAC;
pub const DEFAULT_SALT: [u8; 16] = [
    0xA8, 0x0D, 0xF4, 0x3A, 0x8F, 0xBD, 0x03, 0x08, 0xA7, 0xCA, 0xB8, 0x3E, 0x58, 0x1F, 0x86, 0xB1,
];

#[derive(Clone)]
pub struct VaultKeys {
    pub data_key: [u8; 32],
    pub name_key: [u8; 32],
    pub name_tweak: [u8; 16],
}

impl Drop for VaultKeys {
    fn drop(&mut self) {
        self.data_key.zeroize();
        self.name_key.zeroize();
        self.name_tweak.zeroize();
    }
}

impl VaultKeys {
    pub fn derive(password: &str, salt: Option<&[u8]>) -> Result<Self> {
        let salt = salt.unwrap_or(&DEFAULT_SALT);
        // the `len` field is only a hint for the PHC API; the raw function fills the whole buffer
        let params = scrypt::Params::new(14, 8, 1, 32).map_err(|e| anyhow!("{e}"))?;
        let mut out = [0u8; 80];
        scrypt::scrypt(password.as_bytes(), salt, &params, &mut out).map_err(|e| anyhow!("{e}"))?;
        let mut k = VaultKeys { data_key: [0; 32], name_key: [0; 32], name_tweak: [0; 16] };
        k.data_key.copy_from_slice(&out[0..32]);
        k.name_key.copy_from_slice(&out[32..64]);
        k.name_tweak.copy_from_slice(&out[64..80]);
        out.zeroize();
        Ok(k)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        [&self.data_key[..], &self.name_key[..], &self.name_tweak[..]].concat()
    }

    pub fn from_bytes(b: &[u8]) -> Result<Self> {
        if b.len() != 80 {
            bail!("vault key blob has {} bytes, expected 80", b.len());
        }
        let mut k = VaultKeys { data_key: [0; 32], name_key: [0; 32], name_tweak: [0; 16] };
        k.data_key.copy_from_slice(&b[0..32]);
        k.name_key.copy_from_slice(&b[32..64]);
        k.name_tweak.copy_from_slice(&b[64..80]);
        Ok(k)
    }

    /// Verify a vault `check` value ("v2:" + base64url(magic | nonce | secretbox(validator))).
    pub fn verify_check(&self, check: &str) -> bool {
        let Some(b64) = check.strip_prefix("v2:") else { return false };
        let Ok(raw) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(b64.trim_end_matches('='))
        else {
            return false;
        };
        if raw.len() < 8 + NONCE_SIZE + MAC || &raw[..8] != MAGIC {
            return false;
        }
        open(&self.data_key, &raw[8..8 + NONCE_SIZE], &raw[8 + NONCE_SIZE..]).is_ok()
    }

    /// Content key for an entry: unwrap `wrapped_file_key` if present, else the data key (legacy).
    pub fn file_key(&self, wrapped_b64: Option<&str>) -> Result<[u8; 32]> {
        match wrapped_b64.filter(|s| !s.is_empty()) {
            None => Ok(self.data_key),
            Some(w) => {
                let raw = base64::engine::general_purpose::STANDARD.decode(w).context("wrapped_file_key base64")?;
                if raw.len() <= NONCE_SIZE {
                    bail!("wrapped file key too short");
                }
                let k = open(&self.data_key, &raw[..NONCE_SIZE], &raw[NONCE_SIZE..])?;
                k.try_into().map_err(|_| anyhow!("unwrapped file key has wrong length"))
            }
        }
    }

    /// Wrap a fresh file key for upload: base64(nonce | secretbox(fileKey, dataKey)).
    pub fn wrap_file_key(&self, file_key: &[u8; 32]) -> String {
        let nonce = random_nonce();
        let ct = seal(&self.data_key, &nonce, file_key);
        base64::engine::general_purpose::STANDARD.encode([&nonce[..], &ct[..]].concat())
    }

    pub fn decrypt_name(&self, enc: &str) -> Result<String> {
        if enc.is_empty() {
            return Ok(String::new());
        }
        // Drime stores names with '=' padding (hi-base32); accept both forms
        let raw = data_encoding::BASE32_NOPAD
            .decode(enc.trim_end_matches('=').to_ascii_uppercase().as_bytes())
            .with_context(|| format!("name {enc:?} is not base32"))?;
        if raw.is_empty() || raw.len() % 16 != 0 {
            bail!("encrypted name has bad length {}", raw.len());
        }
        let plain = eme(&self.name_key, &self.name_tweak, &raw, false)?;
        let end = plain.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
        String::from_utf8(plain[..end].to_vec()).context("decrypted name is not UTF-8")
    }

    pub fn encrypt_name(&self, name: &str) -> Result<String> {
        if name.is_empty() {
            return Ok(String::new());
        }
        let mut buf = name.as_bytes().to_vec();
        let pad = 16 - buf.len() % 16;
        buf.extend(std::iter::repeat(0u8).take(pad));
        let ct = eme(&self.name_key, &self.name_tweak, &buf, true)?;
        Ok(data_encoding::BASE32.encode(&ct).to_ascii_lowercase())
    }
}

pub fn random_nonce() -> [u8; NONCE_SIZE] {
    let mut n = [0u8; NONCE_SIZE];
    rand::thread_rng().fill_bytes(&mut n);
    n
}

pub fn random_key() -> [u8; 32] {
    let mut k = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut k);
    k
}

/// NaCl secretbox (tag-prefixed ciphertext, like tweetnacl / libsodium *_easy).
pub fn seal(key: &[u8; 32], nonce: &[u8], plain: &[u8]) -> Vec<u8> {
    let c = XSalsa20Poly1305::new(key.into());
    c.encrypt(nonce.into(), plain).expect("secretbox seal")
}

pub fn open(key: &[u8; 32], nonce: &[u8], ct: &[u8]) -> Result<Vec<u8>> {
    if nonce.len() != NONCE_SIZE {
        bail!("bad nonce length");
    }
    let c = XSalsa20Poly1305::new(key.into());
    c.decrypt(nonce.into(), ct).map_err(|_| anyhow!("secretbox authentication failed"))
}

/// `base + n`, with the nonce read as a BIG-endian number (Drime's `addToNonce`; note that
/// rclone itself counts little-endian, so Drime vault files are not byte-compatible with rclone).
pub fn add_to_nonce(base: &[u8; NONCE_SIZE], mut n: u64) -> [u8; NONCE_SIZE] {
    let mut out = *base;
    let mut carry = 0u16;
    for b in out.iter_mut().rev() {
        if n == 0 && carry == 0 {
            break;
        }
        let s = *b as u16 + (n & 0xff) as u16 + carry;
        *b = (s & 0xff) as u8;
        carry = s >> 8;
        n >>= 8;
    }
    out
}

pub fn encrypted_size(plain: u64) -> u64 {
    let blocks = plain.div_ceil(BLOCK as u64);
    HEADER_SIZE as u64 + plain + blocks * MAC as u64
}

pub fn decrypted_size(enc: u64) -> u64 {
    if enc < HEADER_SIZE as u64 {
        return 0;
    }
    let body = enc - HEADER_SIZE as u64;
    let blocks = body.div_ceil(ENC_BLOCK as u64);
    body.saturating_sub(blocks * MAC as u64)
}

/// Encrypted byte range covering plaintext blocks [first_block, last_block].
pub fn enc_range_for_blocks(first_block: u64, last_block: u64) -> (u64, u64) {
    let start = HEADER_SIZE as u64 + first_block * ENC_BLOCK as u64;
    let end = HEADER_SIZE as u64 + (last_block + 1) * ENC_BLOCK as u64 - 1;
    (start, end)
}

pub fn parse_header(h: &[u8]) -> Result<[u8; NONCE_SIZE]> {
    if h.len() < HEADER_SIZE || &h[..8] != MAGIC {
        bail!("not a Drime vault file (missing RCLONE header)");
    }
    Ok(h[8..HEADER_SIZE].try_into().unwrap())
}

/// Decrypt consecutive encrypted blocks starting at block index `first_block`.
pub fn decrypt_blocks(key: &[u8; 32], base: &[u8; NONCE_SIZE], first_block: u64, enc: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(enc.len());
    for (i, chunk) in enc.chunks(ENC_BLOCK).enumerate() {
        let nonce = add_to_nonce(base, first_block + i as u64);
        out.extend(open(key, &nonce, chunk).with_context(|| format!("block {}", first_block + i as u64))?);
    }
    Ok(out)
}

/// Streaming encryptor for uploads.
pub struct Encryptor {
    key: [u8; 32],
    base: [u8; NONCE_SIZE],
    block: u64,
}

impl Encryptor {
    pub fn new(key: [u8; 32]) -> (Self, Vec<u8>) {
        let base = random_nonce();
        let header = [&MAGIC[..], &base[..]].concat();
        (Encryptor { key, base, block: 0 }, header)
    }
    /// Encrypt one plaintext block (<= 64 KiB; only the last may be short).
    pub fn block(&mut self, plain: &[u8]) -> Vec<u8> {
        let nonce = add_to_nonce(&self.base, self.block);
        self.block += 1;
        seal(&self.key, &nonce, plain)
    }
}

impl Drop for Encryptor {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

// ---------------------------------------------------------------- EME (rfjakob/eme)

fn mult_by_two(inp: &[u8; 16]) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[0] = inp[0].wrapping_mul(2);
    if inp[15] >= 128 {
        out[0] ^= 135;
    }
    for j in 1..16 {
        out[j] = inp[j].wrapping_mul(2);
        if inp[j - 1] >= 128 {
            out[j] = out[j].wrapping_add(1);
        }
    }
    out
}

fn xor16(a: &[u8], b: &[u8]) -> [u8; 16] {
    let mut o = [0u8; 16];
    for i in 0..16 {
        o[i] = a[i] ^ b[i];
    }
    o
}

pub fn eme(key: &[u8; 32], tweak: &[u8; 16], data: &[u8], encrypt: bool) -> Result<Vec<u8>> {
    if data.len() % 16 != 0 || data.is_empty() {
        bail!("EME input must be a non-empty multiple of 16 bytes");
    }
    let m = data.len() / 16;
    if m > 128 {
        bail!("EME input too long");
    }
    let bc = Aes256::new(key.into());
    let enc = |b: &[u8; 16]| -> [u8; 16] {
        let mut blk = aes::Block::clone_from_slice(b);
        bc.encrypt_block(&mut blk);
        blk.into()
    };
    let tr = |b: &[u8; 16]| -> [u8; 16] {
        let mut blk = aes::Block::clone_from_slice(b);
        if encrypt {
            bc.encrypt_block(&mut blk);
        } else {
            bc.decrypt_block(&mut blk);
        }
        blk.into()
    };
    // L table: L0 = 2*E(0), Li = 2*L(i-1)
    let mut ltable = Vec::with_capacity(m);
    let mut li = enc(&[0u8; 16]);
    for _ in 0..m {
        li = mult_by_two(&li);
        ltable.push(li);
    }
    let mut c: Vec<[u8; 16]> = (0..m)
        .map(|j| tr(&xor16(&data[j * 16..j * 16 + 16], &ltable[j])))
        .collect();
    let mut mp = xor16(&c[0], tweak);
    for cj in c.iter().skip(1) {
        mp = xor16(&mp, cj);
    }
    let mc = tr(&mp);
    let mut mm = xor16(&mp, &mc);
    for cj in c.iter_mut().skip(1) {
        mm = mult_by_two(&mm);
        *cj = xor16(cj, &mm);
    }
    let mut ccc1 = xor16(&mc, tweak);
    for cj in c.iter().skip(1) {
        ccc1 = xor16(&ccc1, cj);
    }
    c[0] = ccc1;
    let mut out = Vec::with_capacity(data.len());
    for (j, cj) in c.iter().enumerate() {
        out.extend_from_slice(&xor16(&tr(cj), &ltable[j]));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eme_roundtrip() {
        let k = [7u8; 32];
        let t = [9u8; 16];
        for len in [16, 32, 48, 256] {
            let p: Vec<u8> = (0..len).map(|i| i as u8).collect();
            let c = eme(&k, &t, &p, true).unwrap();
            assert_ne!(c, p);
            assert_eq!(eme(&k, &t, &c, false).unwrap(), p);
        }
    }

    // Vectors generated with the EME code cut from Drime's web bundle (tools/eme_vectors.js).
    #[test]
    fn eme_matches_drime_web() {
        let p: Vec<u8> = (0..48u8).collect();
        let c = eme(&[0x11; 32], &[0x22; 16], &p, true).unwrap();
        assert_eq!(
            hex(&c),
            "85a2603a03dff13053081bf66739a9a230400b6438cd7eaed6a11b3060ba3f7dff230254111e83e36cb23dc8c0f404e6"
        );
    }

    #[test]
    fn names_match_drime_web() {
        let k = VaultKeys { data_key: [0; 32], name_key: [0x33; 32], name_tweak: [0x44; 16] };
        for (n, e) in [
            ("a", "sllnynip56rthjkzdgh6ge3jny======"),
            ("hello world.txt", "auagkmdpyi6edpkyrxhy7rvzue======"),
            ("exactly16bytes!!", "iyhaomalbltx6jqog3ohmy4h6wry6c5ivwnr5hal6hdeonfxehwq===="),
        ] {
            assert_eq!(k.encrypt_name(n).unwrap(), e);
            assert_eq!(k.decrypt_name(e).unwrap(), n);
            // names written without padding by other clients still decode
            assert_eq!(k.decrypt_name(e.trim_end_matches('=')).unwrap(), n);
        }
    }

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    #[test]
    fn names_roundtrip() {
        let k = VaultKeys { data_key: [1; 32], name_key: [2; 32], name_tweak: [3; 16] };
        for n in ["a", "hello world.txt", "exactly16bytes!!", "Ünïcødé ✓.pdf"] {
            let e = k.encrypt_name(n).unwrap();
            assert!(e.chars().all(|c| c.is_ascii_lowercase() || ('2'..='7').contains(&c) || c == '='));
            assert_eq!(k.decrypt_name(&e).unwrap(), n);
        }
    }

    #[test]
    fn content_roundtrip_and_sizes() {
        let key = random_key();
        let plain: Vec<u8> = (0..(BLOCK * 2 + 123)).map(|i| (i * 31) as u8).collect();
        let (mut e, header) = Encryptor::new(key);
        let mut enc = header.clone();
        for b in plain.chunks(BLOCK) {
            enc.extend(e.block(b));
        }
        assert_eq!(enc.len() as u64, encrypted_size(plain.len() as u64));
        assert_eq!(decrypted_size(enc.len() as u64), plain.len() as u64);
        let base = parse_header(&enc).unwrap();
        // random access: second block only
        let (s, end) = enc_range_for_blocks(1, 1);
        let mid = decrypt_blocks(&key, &base, 1, &enc[s as usize..=(end as usize).min(enc.len() - 1)]).unwrap();
        assert_eq!(mid, &plain[BLOCK..BLOCK * 2]);
        let all = decrypt_blocks(&key, &base, 0, &enc[HEADER_SIZE..]).unwrap();
        assert_eq!(all, plain);
    }

    #[test]
    fn wrap_unwrap() {
        let k = VaultKeys { data_key: [5; 32], name_key: [6; 32], name_tweak: [7; 16] };
        let fk = random_key();
        let w = k.wrap_file_key(&fk);
        assert_eq!(k.file_key(Some(&w)).unwrap(), fk);
        assert_eq!(k.file_key(None).unwrap(), k.data_key);
    }

    // Vectors from the libsodium.dll shipped with the Drime desktop app (tools/sodium_vectors.py).
    #[test]
    fn secretbox_matches_libsodium() {
        let nonce: Vec<u8> = (0..24u8).collect();
        let ct = seal(&[5; 32], &nonce, b"drime vault test message");
        assert_eq!(hex(&ct), "4836eba7cbaecabeb5d4e3ce959a8acaf1c8bea0462530732e9634f559ddae2e571ab2449771664d");
        assert_eq!(open(&[5; 32], &nonce, &ct).unwrap(), b"drime vault test message");
    }

    #[test]
    fn scrypt_matches_libsodium() {
        let salt: Vec<u8> = (0..16u8).collect();
        let k = VaultKeys::derive("correct horse", Some(&salt)).unwrap();
        assert_eq!(
            hex(&k.to_bytes()),
            "25b376840366f4d3b0e21e414476676e3cd0e89af4430356a234ce0b65a021b56233e7b0b24f07bc9340195f19c90a1da7562514ed0762a6dae3c27ff5b07d62effa6d6cbdc29bcee88f19297b175b47"
        );
    }

    #[test]
    fn nonce_carry_big_endian() {
        // matches Drime web addToNonce: last byte first
        let mut b = [0u8; 24];
        b[23] = 0xff;
        let n = add_to_nonce(&b, 1);
        assert_eq!(n[23], 0);
        assert_eq!(n[22], 1);
        let n = add_to_nonce(&[0u8; 24], 0x0102);
        assert_eq!((n[22], n[23]), (1, 2));
        assert_eq!(add_to_nonce(&b, 0), b);
    }
}

/// Lowercase hex SHA-256 of some bytes.
pub fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}
