//! 密码哈希（原 Python 版 pbkdf2_sha256）、客户端令牌、secret_store 的 Fernet 兼容实现。

use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hmac::{Hmac, Mac};
use rand::RngCore;
use sha1::Sha1;
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;
type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;
type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;

const KDF_DOMAIN: &str = "rustdesk-api:secret-store:";
const PREFIX_V2: &str = "enc:v2:";
const LEGACY_V1: &str = "enc:v1:";
const KID_LENGTH: usize = 16;

/// 严格判定一个值是否为合法密文（v1 为 `enc:v1:<token>`，v2 为
/// `enc:v2:<16 位十六进制 kid>:<token>`）。其它以 `enc:v` 开头的文本只是恰好长成
/// 这样的明文（用户口令等），不能当成密文跳过加密，也不能阻止写入。
fn is_ciphertext_shape(value: &str) -> bool {
    fn valid_body(token: &str) -> bool {
        !token.is_empty()
            && token
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '='))
    }
    if let Some(rest) = value.strip_prefix(LEGACY_V1) {
        return valid_body(rest);
    }
    if let Some(rest) = value.strip_prefix(PREFIX_V2) {
        let Some((kid_part, token)) = rest.split_once(':') else {
            return false;
        };
        return kid_part.len() == KID_LENGTH
            && kid_part.chars().all(|c| c.is_ascii_hexdigit())
            && valid_body(token);
    }
    false
}

pub fn b64url(data: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(data)
}

pub fn b64url_decode(text: &str) -> Result<Vec<u8>, String> {
    URL_SAFE_NO_PAD
        .decode(text.trim_end_matches('='))
        .map_err(|e| e.to_string())
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// 原 Python 版 throttle 用 sha1 生成缓存键；这里与之保持同一摘要，才能共用限流计数。
pub fn sha1_hex(data: &[u8]) -> String {
    hex::encode(Sha1::digest(data))
}

pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("hmac key");
    mac.update(msg);
    mac.finalize().into_bytes().to_vec()
}

/// 原 Python 版 的 pbkdf2_sha256 哈希格式：pbkdf2_sha256$<iterations>$<salt>$<b64>。
pub fn hash_password(password: &str) -> String {
    const ITERATIONS: u32 = 1500000;
    let mut salt_bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut salt_bytes);
    let salt: String = salt_bytes.iter().map(|b| format!("{:x}", b)).collect();
    let dk = pbkdf2_sha256(password.as_bytes(), salt.as_bytes(), ITERATIONS);
    let encoded = base64::engine::general_purpose::STANDARD.encode(dk);
    ["pbkdf2_sha256", &ITERATIONS.to_string(), &salt, &encoded].join("$")
}

fn pbkdf2_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut out = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(password, salt, iterations, &mut out);
    out
}

pub fn verify_password(password: &str, encoded: &str) -> bool {
    if encoded.is_empty() || encoded.starts_with('!') {
        return false;
    }
    let parts: Vec<&str> = encoded.split('$').collect();
    if parts.len() != 4 || parts[0] != "pbkdf2_sha256" {
        return false;
    }
    let Ok(iterations) = parts[1].parse::<u32>() else {
        return false;
    };
    let Ok(expected) = base64::engine::general_purpose::STANDARD.decode(parts[3]) else {
        return false;
    };
    let dk = pbkdf2_sha256(password.as_bytes(), parts[2].as_bytes(), iterations);
    constant_time_eq(&dk, &expected)
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn generate_token() -> String {
    let mut buf = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut buf);
    b64url(&buf)
}

/// 等价 Python `secrets.token_urlsafe(nbytes)`：nbytes 个随机字节的 urlsafe base64（无填充）。
pub fn token_urlsafe(nbytes: usize) -> String {
    let mut buf = vec![0u8; nbytes];
    rand::thread_rng().fill_bytes(&mut buf);
    b64url(&buf)
}

pub fn hash_token(token: &str) -> String {
    sha256_hex(token.as_bytes())
}

pub fn derive_web_token(material: &str, session_key: &str) -> String {
    let mut msg = b"rustdesk-api:web-token:v1:".to_vec();
    msg.extend_from_slice(session_key.as_bytes());
    b64url(&hmac_sha256(material.as_bytes(), &msg))
}

// ---------------------------------------------------------------- Fernet

fn fernet_key(material: &str, version: &str) -> Result<[u8; 32], String> {
    if material.is_empty() {
        return Err("secret storage key is not configured".to_string());
    }
    let digest = Sha256::digest(format!("{}{}:{}", KDF_DOMAIN, version, material).as_bytes());
    let mut key = [0u8; 32];
    key.copy_from_slice(&digest);
    Ok(key)
}

fn kid(material: &str) -> String {
    sha256_hex(format!("{}v2:{}", KDF_DOMAIN, material).as_bytes())[..KID_LENGTH].to_string()
}

pub fn fernet_encrypt(material: &str, version: &str, plaintext: &str) -> Result<String, String> {
    let key = fernet_key(material, version)?;
    let signing_key = &key[..16];
    let encryption_key = &key[16..];
    let mut iv = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut iv);
    let ts = time::OffsetDateTime::now_utc().unix_timestamp() as u64;
    let mut body = Vec::with_capacity(plaintext.len() + 32);
    body.push(0x80u8);
    body.extend_from_slice(&ts.to_be_bytes());
    body.extend_from_slice(&iv);
    let cipher = Aes128CbcEnc::new(encryption_key.into(), &iv.into());
    let ct = cipher.encrypt_padded_vec_mut::<Pkcs7>(plaintext.as_bytes());
    body.extend_from_slice(&ct);
    let mac = hmac_sha256(signing_key, &body);
    body.extend_from_slice(&mac);
    Ok(b64url(&body))
}

pub fn fernet_decrypt(material: &str, version: &str, token: &str) -> Result<String, String> {
    let key = fernet_key(material, version)?;
    let signing_key = &key[..16];
    let encryption_key = &key[16..];
    let raw = b64url_decode(token)?;
    if raw.len() < 1 + 8 + 16 + 16 + 32 || raw[0] != 0x80 {
        return Err("InvalidToken".to_string());
    }
    let (signed, mac) = raw.split_at(raw.len() - 32);
    let expected = hmac_sha256(signing_key, signed);
    if !constant_time_eq(&expected, mac) {
        return Err("InvalidToken".to_string());
    }
    let iv = &raw[9..25];
    let ct = &raw[25..raw.len() - 32];
    let dec = Aes128CbcDec::new(encryption_key.into(), iv.into());
    let pt = dec
        .decrypt_padded_vec_mut::<Pkcs7>(ct)
        .map_err(|_| "InvalidToken".to_string())?;
    String::from_utf8(pt).map_err(|_| "InvalidToken".to_string())
}

pub struct SecretStore {
    pub current_material: String,
    pub old_keys: Vec<String>,
    pub legacy_materials: Vec<String>,
}

impl SecretStore {
    pub fn new(secret_key: &str, encryption_key: &str, old_keys: &[String]) -> SecretStore {
        let current = if encryption_key.trim().is_empty() {
            secret_key.trim().to_string()
        } else {
            encryption_key.trim().to_string()
        };
        let mut legacy = Vec::new();
        for m in [encryption_key.trim(), secret_key.trim()] {
            if !m.is_empty() && !legacy.iter().any(|x| x == m) {
                legacy.push(m.to_string());
            }
        }
        SecretStore {
            current_material: current,
            old_keys: old_keys
                .iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            legacy_materials: legacy,
        }
    }

    pub fn encrypt(&self, value: &str) -> Result<String, String> {
        if value.is_empty() || is_ciphertext_shape(value) {
            return Ok(value.to_string());
        }
        let token = fernet_encrypt(&self.current_material, "v2", value)?;
        Ok(format!(
            "{}:{}:{}",
            PREFIX_V2.trim_end_matches(':'),
            kid(&self.current_material),
            token
        ))
    }

    pub fn decrypt(&self, value: &str) -> Result<String, String> {
        if value.is_empty() || !is_ciphertext_shape(value) {
            return Ok(value.to_string());
        }
        if let Some(rest) = value.strip_prefix(LEGACY_V1) {
            for m in &self.legacy_materials {
                if let Ok(v) = fernet_decrypt(m, "v1", rest) {
                    return Ok(v);
                }
            }
            return Err("legacy stored secret cannot be decrypted".to_string());
        }
        if let Some(payload) = value.strip_prefix(PREFIX_V2) {
            let Some((kid_part, token)) = payload.split_once(':') else {
                return Err("malformed v2 encrypted secret".to_string());
            };
            if kid_part.len() != KID_LENGTH || token.is_empty() {
                return Err("malformed v2 encrypted secret".to_string());
            }
            let mut materials = vec![self.current_material.clone()];
            for k in &self.old_keys {
                if !materials.iter().any(|m| m == k) {
                    materials.push(k.clone());
                }
            }
            for m in materials {
                if kid(&m) == kid_part {
                    return fernet_decrypt(&m, "v2", token)
                        .map_err(|_| "stored secret cannot be decrypted".to_string());
                }
            }
            return Err("encryption key id is not configured".to_string());
        }
        Err("unsupported encrypted secret version".to_string())
    }

    /// 用当前材料重新加密一个密文（先解密成功才写入，避免覆盖掉解不开的旧密文）。
    pub fn rotate(&self, value: &str) -> Result<String, String> {
        let plain = self.decrypt(value)?;
        self.encrypt(&plain)
    }

    pub fn needs_rotation(&self, value: &str) -> bool {
        if value.is_empty() {
            return false;
        }
        if !is_ciphertext_shape(value) || value.starts_with(LEGACY_V1) {
            return true;
        }
        let rest = value.strip_prefix(PREFIX_V2).unwrap_or("");
        let k = rest.split(':').next().unwrap_or("");
        k != kid(&self.current_material)
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    /// 全部夹具由 Python 侧（原 Python 版 / cryptography）算出，用来钉死跨语言兼容性。
    const MATERIAL: &str = "unit-test-secret-material";
    const DJANGO_HASH: &str =
        "pbkdf2_sha256$1500000$fixedsalt01$pH8sdEFA0SI3h8VOOSTb1KpEHvf286S7mvb+L6JxZD0=";
    const PY_FERNET: &str = "gAAAAABrNnPU2XHBXpdghDi6OaoOo0rg6ApuQ2ZP1rss--xQ-D_-zgJQtzwLabyVLB7QZkyJwt1J2xhBjxH1jcMqNNxL_Taf_A==";
    const PY_WEB_TOKEN: &str = "GTfXDQxbLgc5SUjSEcLYgOLxD63PeXxvDUwNZIWrQGc";

    #[test]
    fn accepts_legacy_pbkdf2_hash() {
        assert!(verify_password("Unit@12345", DJANGO_HASH));
        assert!(!verify_password("unit@12345", DJANGO_HASH));
        assert!(!verify_password("", DJANGO_HASH));
    }

    #[test]
    fn hash_password_roundtrip() {
        let encoded = hash_password("Unit@12345");
        assert!(encoded.starts_with("pbkdf2_sha256$1500000$"));
        assert!(verify_password("Unit@12345", &encoded));
        assert!(!verify_password("Unit@123456", &encoded));
    }

    #[test]
    fn rejects_malformed_hashes() {
        assert!(!verify_password("x", ""));
        assert!(!verify_password("x", "!unusable"));
        assert!(!verify_password("x", "pbkdf2_sha256$abc$salt$b64"));
        assert!(!verify_password("x", "md5$1$salt$b64"));
        assert!(!verify_password("x", "pbkdf2_sha256$1$salt$not-base64!"));
    }

    #[test]
    fn decrypts_python_fernet_token() {
        assert_eq!(kid(MATERIAL), "bd5c2381c8891c2f");
        assert_eq!(
            fernet_decrypt(MATERIAL, "v2", PY_FERNET).unwrap(),
            "hello-秘密"
        );
        assert!(fernet_decrypt("other-material", "v2", PY_FERNET).is_err());
    }

    #[test]
    fn fernet_roundtrip() {
        let token = fernet_encrypt(MATERIAL, "v2", "秘密-abc").unwrap();
        assert_eq!(fernet_decrypt(MATERIAL, "v2", &token).unwrap(), "秘密-abc");
        assert!(fernet_decrypt(MATERIAL, "v1", &token).is_err());
    }

    #[test]
    fn web_token_matches_python() {
        assert_eq!(derive_web_token(MATERIAL, "session-key-1"), PY_WEB_TOKEN);
    }

    #[test]
    fn token_shape() {
        let token = generate_token();
        assert_eq!(token.len(), 43);
        assert_eq!(hash_token(&token).len(), 64);
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }

    #[test]
    fn secret_store_roundtrip_and_rotation() {
        let store = SecretStore::new(MATERIAL, MATERIAL, &[]);
        let enc = store.encrypt("hello").unwrap();
        assert!(enc.starts_with("enc:v2:bd5c2381c8891c2f:"));
        assert_eq!(store.decrypt(&enc).unwrap(), "hello");
        assert!(!store.needs_rotation(&enc));
        // 明文与空值原样透传，与 Python is_encrypted 判定一致。
        assert_eq!(store.decrypt("plain").unwrap(), "plain");
        assert_eq!(store.encrypt("").unwrap(), "");
        assert!(!store.needs_rotation(""));

        let old = SecretStore::new("old-material", "old-material", &[]);
        let old_enc = old.encrypt("legacy").unwrap();
        assert!(store.needs_rotation(&old_enc));
        assert!(store.decrypt(&old_enc).is_err());
        let rotated = SecretStore::new(MATERIAL, MATERIAL, &["old-material".to_string()]);
        assert_eq!(rotated.decrypt(&old_enc).unwrap(), "legacy");
    }
}
