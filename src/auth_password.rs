//! argon2id in PHC form, with a per-process memory cap. The semaphore is not the
//! `auth_rate_limits` counter: it limits how many hashes run at once in this process.
//! Hash and verify do not take a pool or a transaction. Password sign-up calls them outside the session
//! transaction, so a connection and the memory budget are not held at the same time.
//! An imported scrypt PHC is verified under the same cap and, if it is accepted, `needs_rehash` stays
//! true so it can be rewritten to argon2id. A scrypt that needs more than one slot (Better Auth:
//! `ln=14,r=16`, 32 MiB) takes both permits. scrypt verify tries the raw bytes and,
//! if those do not match and NFKC changes them, the NFKC form (Better Auth). There is no common-password list: the
//! source license has still not been verified.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use argon2::{Algorithm, Argon2, Params, Version};
use password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use tokio::sync::Semaphore;

/// KiB per hash. OWASP floor: 19 MiB.
pub const ARGON2_MEMORY_KIB: u32 = 19 * 1024;
/// Passes. OWASP floor.
pub const ARGON2_TIME_COST: u32 = 2;
/// Lanes. OWASP floor.
pub const ARGON2_PARALLELISM: u32 = 1;
/// `v=19` in the PHC (`0x13`).
pub const ARGON2_VERSION: u32 = 0x13;
/// Identity of the parameters for a new hash. If they change, `needs_rehash` reports it.
pub const PARAMS_ID: &str = "argon2id-v19-m19456-t2-p1";
/// Hashes at once in this process. `N * ARGON2_MEMORY_KIB` does not exceed [`MEMORY_CAP_KIB`].
pub const MAX_CONCURRENT: usize = 2;
/// Process cap, in KiB. Two 19 MiB hashes.
pub const MEMORY_CAP_KIB: u32 = ARGON2_MEMORY_KIB * MAX_CONCURRENT as u32;
/// A stored PHC cannot ask for more memory than one slot of the cap.
pub const VERIFY_MAX_MEMORY_KIB: u32 = ARGON2_MEMORY_KIB;
/// A stored PHC cannot ask for more passes than this (4× the new cost).
pub const VERIFY_MAX_TIME: u32 = 8;
/// Lanes accepted when verifying. argon2 memory is the total, not per lane.
pub const VERIFY_MAX_LANES: u32 = 4;
/// Maximum work for a stored scrypt: `N * r * p` of `ln=14,r=16,p=1` (Better Auth).
/// `p = 1` does not change the product (`2^14 * 16`).
pub const SCRYPT_MAX_WORK: u64 = 16_384 * 16;
/// Maximum memory for a stored scrypt (`128 * r * 2^ln`), in KiB: the process cap.
/// More than one slot takes both permits.
pub const SCRYPT_MAX_MEMORY_KIB: u32 = MEMORY_CAP_KIB;
/// Maximum `p` for a stored scrypt. It is not a default: the PHC must include `p`.
pub const SCRYPT_MAX_P: u64 = 4;
/// Minimum length of a new password, in Unicode scalar values. Verify does not enforce it.
pub const MIN_PASSWORD_CHARS: usize = 10;
/// Maximum length of a new password, in bytes.
pub const MAX_PASSWORD_BYTES: usize = 1024;

static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static DUMMY: OnceLock<String> = OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasswordErr {
    TooShort,
    TooLong,
    InvalidHash,
    NotArgon2id,
    Unsupported,
    Mismatch,
    Task,
    Internal,
}

impl PasswordErr {
    pub const fn message(self) -> &'static str {
        match self {
            Self::TooShort => "password too short",
            Self::TooLong => "password too long",
            Self::InvalidHash => "invalid hash",
            Self::NotArgon2id => "hash is not argon2id",
            Self::Unsupported => "unsupported hash",
            Self::Mismatch => "incorrect password",
            Self::Task => "argon2: the task failed",
            Self::Internal => "internal error",
        }
    }
}

impl std::fmt::Display for PasswordErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

struct PhcParams {
    memory_kib: u32,
    time_cost: u32,
    lanes: u32,
}

impl PhcParams {
    fn is_current(&self) -> bool {
        self.memory_kib == ARGON2_MEMORY_KIB
            && self.time_cost == ARGON2_TIME_COST
            && self.lanes == ARGON2_PARALLELISM
    }
}

/// Peak number of hashes that got in under the cap since the last [`reset_in_flight_peak`].
pub fn in_flight_peak() -> usize {
    PEAK.load(Ordering::SeqCst)
}

pub fn reset_in_flight_peak() {
    PEAK.store(0, Ordering::SeqCst);
}

/// Hashes holding a slot right now. One waiting on the semaphore does not count.
pub fn hashes_in_flight() -> usize {
    IN_FLIGHT.load(Ordering::SeqCst)
}

/// New hash. argon2id, PHC, parameters [`PARAMS_ID`]. It does not run inside a transaction:
/// it does not take a pool. The length is validated before taking a slot of the cap.
pub async fn hash_password(password: &str) -> Result<String, PasswordErr> {
    validate_new_password(password)?;
    let password = password.to_string();
    in_pool(move || hash_blocking(&password)).await
}

/// Verifies a PHC. argon2id goes through [`inspect_phc`]. scrypt goes through [`inspect_scrypt`].
/// Anything that asks for more memory or work than the cap is rejected before taking a slot.
/// It does not enforce the minimum length (an import may come with a different policy).
pub async fn verify_password(password: &str, phc: &str) -> Result<(), PasswordErr> {
    match inspect_phc(phc) {
        Ok(params) => {
            let password = password.to_string();
            let phc = phc.to_string();
            in_pool(move || verify_blocking(&password, &phc, params)).await
        }
        Err(PasswordErr::NotArgon2id) => {
            let slots = inspect_scrypt(phc)?;
            let password = password.to_string();
            let phc = phc.to_string();
            in_pool_slots(slots, move || verify_scrypt_blocking(&password, &phc)).await
        }
        Err(err) => Err(err),
    }
}

/// A verify with the same cost when the user does not exist. The fixed string is not a credential.
pub async fn verify_dummy() -> Result<(), PasswordErr> {
    let phc = dummy_phc().await?;
    match verify_password(DUMMY_OTHER, &phc).await {
        Err(PasswordErr::Mismatch) => Ok(()),
        Ok(()) => Err(PasswordErr::Internal),
        Err(err) => Err(err),
    }
}

/// `true` if the PHC is not the current argon2id. scrypt too: it is verified, and
/// sign-in rewrites it to argon2id.
pub fn needs_rehash(phc: &str) -> bool {
    match inspect_phc(phc) {
        Ok(params) => !params.is_current(),
        Err(_) => true,
    }
}

/// Runs `work` in one slot of the cap. The permit lives inside the blocking thread: if the
/// caller cancels, the hash keeps going and the slot is not released early.
#[doc(hidden)]
pub async fn run_in_hash_pool<T, F>(work: F) -> Result<T, PasswordErr>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, PasswordErr> + Send + 'static,
{
    in_pool(work).await
}

pub(crate) fn validate_new_password(password: &str) -> Result<(), PasswordErr> {
    if password.chars().count() < MIN_PASSWORD_CHARS {
        return Err(PasswordErr::TooShort);
    }
    if password.len() > MAX_PASSWORD_BYTES {
        return Err(PasswordErr::TooLong);
    }
    Ok(())
}

fn permits() -> &'static Arc<Semaphore> {
    static SEM: OnceLock<Arc<Semaphore>> = OnceLock::new();
    SEM.get_or_init(|| Arc::new(Semaphore::new(MAX_CONCURRENT)))
}

async fn in_pool<T, F>(work: F) -> Result<T, PasswordErr>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, PasswordErr> + Send + 'static,
{
    in_pool_slots(1, work).await
}

/// Like [`in_pool`], with `slots` permits (1 or 2). A 32 MiB scrypt takes both slots, so
/// the [`MEMORY_CAP_KIB`] cap holds. [`Flight`] counts one: it is a single hash.
async fn in_pool_slots<T, F>(slots: u32, work: F) -> Result<T, PasswordErr>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, PasswordErr> + Send + 'static,
{
    let slots = slots.clamp(1, MAX_CONCURRENT as u32);
    let permit = Arc::clone(permits())
        .acquire_many_owned(slots)
        .await
        .map_err(|_| PasswordErr::Task)?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let _flight = Flight::enter();
        work()
    })
    .await
    .map_err(|_| PasswordErr::Task)?
}

struct Flight;

impl Flight {
    fn enter() -> Self {
        let now = IN_FLIGHT.fetch_add(1, Ordering::SeqCst) + 1;
        let mut peak = PEAK.load(Ordering::SeqCst);
        while now > peak {
            match PEAK.compare_exchange_weak(peak, now, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => break,
                Err(seen) => peak = seen,
            }
        }
        Self
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
    }
}

fn hash_blocking(password: &str) -> Result<String, PasswordErr> {
    let mut bytes = [0u8; 16];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut bytes);
    let salt = SaltString::encode_b64(&bytes).map_err(|_| PasswordErr::Internal)?;
    let argon = hasher(ARGON2_MEMORY_KIB, ARGON2_TIME_COST, ARGON2_PARALLELISM, PasswordErr::Internal)?;
    let hash = argon
        .hash_password(password.as_bytes(), &salt)
        .map_err(|_| PasswordErr::Internal)?;
    Ok(hash.to_string())
}

/// Test scrypt PHC (`ln=10,r=8,p=1`, within the cap). Used by the integration test.
/// It is not a production hash: new hashes are still argon2id.
#[doc(hidden)]
pub async fn scrypt_phc_for_test(password: &str) -> Result<String, PasswordErr> {
    let password = password.to_string();
    in_pool(move || hash_scrypt_blocking(&password)).await
}

fn verify_blocking(password: &str, phc: &str, params: PhcParams) -> Result<(), PasswordErr> {
    let argon = hasher(params.memory_kib, params.time_cost, params.lanes, PasswordErr::Unsupported)?;
    let parsed = PasswordHash::new(phc).map_err(|_| PasswordErr::InvalidHash)?;
    argon
        .verify_password(password.as_bytes(), &parsed)
        .map_err(|_| PasswordErr::Mismatch)
}

fn hasher(memory_kib: u32, time_cost: u32, lanes: u32, err: PasswordErr) -> Result<Argon2<'static>, PasswordErr> {
    let params = Params::new(memory_kib, time_cost, lanes, None).map_err(|_| err)?;
    Ok(Argon2::new(Algorithm::Argon2id, Version::V0x13, params))
}

/// `PasswordHash::new` rejects an output shorter than 10 bytes before returning the id.
/// Without the last field the algorithm and cost are visible; the length is checked after the cap.
fn parse_phc(phc: &str) -> Result<(PasswordHash<'_>, bool), PasswordErr> {
    match PasswordHash::new(phc) {
        Ok(parsed) => Ok((parsed, true)),
        Err(password_hash::Error::OutputSize { .. }) => {
            let Some((head, _)) = phc.rsplit_once('$') else {
                return Err(PasswordErr::InvalidHash);
            };
            let parsed = PasswordHash::new(head).map_err(|_| PasswordErr::InvalidHash)?;
            if parsed.hash.is_some() {
                return Err(PasswordErr::InvalidHash);
            }
            Ok((parsed, false))
        }
        Err(_) => Err(PasswordErr::InvalidHash),
    }
}

fn inspect_phc(phc: &str) -> Result<PhcParams, PasswordErr> {
    let (parsed, output_in_phc) = parse_phc(phc)?;
    if parsed.algorithm.as_str() != "argon2id" {
        return Err(PasswordErr::NotArgon2id);
    }
    // password-hash's `Decimal` is a `u32`. Only an explicit v=19 is accepted.
    let version = parsed.version.ok_or(PasswordErr::InvalidHash)?;
    if version != ARGON2_VERSION {
        return Err(PasswordErr::Unsupported);
    }
    let mut memory_kib = None;
    let mut time_cost = None;
    let mut lanes = None;
    for (ident, value) in parsed.params.iter() {
        let slot = match ident.as_str() {
            "m" => &mut memory_kib,
            "t" => &mut time_cost,
            "p" => &mut lanes,
            _ => return Err(PasswordErr::Unsupported),
        };
        let number: u32 = value.as_str().parse().map_err(|_| PasswordErr::InvalidHash)?;
        if slot.replace(number).is_some() {
            return Err(PasswordErr::InvalidHash);
        }
    }
    let memory_kib = memory_kib.ok_or(PasswordErr::InvalidHash)?;
    let time_cost = time_cost.ok_or(PasswordErr::InvalidHash)?;
    let lanes = lanes.ok_or(PasswordErr::InvalidHash)?;
    if lanes == 0 || lanes > VERIFY_MAX_LANES || time_cost == 0 || time_cost > VERIFY_MAX_TIME {
        return Err(PasswordErr::Unsupported);
    }
    if memory_kib < lanes.saturating_mul(8) || memory_kib > VERIFY_MAX_MEMORY_KIB {
        return Err(PasswordErr::Unsupported);
    }
    // An output the crate cannot parse does not take a slot. The cap has already been applied.
    if !output_in_phc {
        return Err(PasswordErr::InvalidHash);
    }
    Ok(PhcParams { memory_kib, time_cost, lanes })
}

/// Standard scrypt PHC, without a version: `$scrypt$ln=<n>,r=<n>,p=<n>$<salt>$<hash>`.
/// `ln`, `r` and `p` are required (if they are missing, the crate uses a ~128 MiB default).
/// Memory is `128 * r * 2^ln` bytes, capped at [`SCRYPT_MAX_MEMORY_KIB`]. Work is `N * r * p`.
/// Returns how many slots of the cap it needs: 1, or 2 if it exceeds one argon2 slot.
fn inspect_scrypt(phc: &str) -> Result<u32, PasswordErr> {
    let (parsed, _) = parse_phc(phc)?;
    if parsed.algorithm.as_str() != "scrypt" {
        return Err(PasswordErr::NotArgon2id);
    }
    if parsed.version.is_some() {
        return Err(PasswordErr::Unsupported);
    }
    let mut ln = None;
    let mut r = None;
    let mut p = None;
    for (ident, value) in parsed.params.iter() {
        let slot = match ident.as_str() {
            "ln" => &mut ln,
            "r" => &mut r,
            "p" => &mut p,
            _ => return Err(PasswordErr::Unsupported),
        };
        let number: u64 = value.as_str().parse().map_err(|_| PasswordErr::InvalidHash)?;
        if slot.replace(number).is_some() {
            return Err(PasswordErr::InvalidHash);
        }
    }
    let ln = u32::try_from(ln.ok_or(PasswordErr::InvalidHash)?).map_err(|_| PasswordErr::Unsupported)?;
    let r = r.ok_or(PasswordErr::InvalidHash)?;
    let p = p.ok_or(PasswordErr::InvalidHash)?;
    let slots = scrypt_cost(ln, r, p)?;
    let Some(salt) = parsed.salt else {
        return Err(PasswordErr::InvalidHash);
    };
    let mut salt_buf = [0u8; 64];
    let salt_len = salt.decode_b64(&mut salt_buf).map_err(|_| PasswordErr::InvalidHash)?.len();
    if !(8..=64).contains(&salt_len) {
        return Err(PasswordErr::InvalidHash);
    }
    let hash_len = parsed.hash.as_ref().map(|out| out.len()).unwrap_or(0);
    if !(16..=64).contains(&hash_len) {
        return Err(PasswordErr::InvalidHash);
    }
    Ok(slots)
}

fn scrypt_cost(ln: u32, r: u64, p: u64) -> Result<u32, PasswordErr> {
    if !(1..=20).contains(&ln) || r == 0 || p == 0 || p > SCRYPT_MAX_P {
        return Err(PasswordErr::Unsupported);
    }
    let n = 1u64 << ln;
    let memory = 128u64
        .checked_mul(r)
        .and_then(|value| value.checked_mul(n))
        .ok_or(PasswordErr::Unsupported)?;
    let work = n
        .checked_mul(r)
        .and_then(|value| value.checked_mul(p))
        .ok_or(PasswordErr::Unsupported)?;
    let cap = u64::from(SCRYPT_MAX_MEMORY_KIB).saturating_mul(1024);
    if memory > cap || work > SCRYPT_MAX_WORK {
        return Err(PasswordErr::Unsupported);
    }
    let slot = u64::from(VERIFY_MAX_MEMORY_KIB).saturating_mul(1024);
    Ok(if memory > slot { 2 } else { 1 })
}

/// Verifies the bytes as they arrive first. Only if that fails and the NFKC form differs does it
/// try the NFKC form (Better Auth normalizes before scrypt). A generic scrypt from a system that
/// does not normalize gets in with the raw bytes. The two runs go one after the other on the same
/// thread with the same permits: memory stays under the cap and the worst case is twice the time,
/// only for a password that NFKC changes. An ASCII password runs once.
fn verify_scrypt_blocking(password: &str, phc: &str) -> Result<(), PasswordErr> {
    use unicode_normalization::UnicodeNormalization;
    inspect_scrypt(phc)?;
    let parsed = PasswordHash::new(phc).map_err(|_| PasswordErr::InvalidHash)?;
    if scrypt::Scrypt.verify_password(password.as_bytes(), &parsed).is_ok() {
        return Ok(());
    }
    let normalized: String = password.nfkc().collect();
    if normalized == password {
        return Err(PasswordErr::Mismatch);
    }
    scrypt::Scrypt
        .verify_password(normalized.as_bytes(), &parsed)
        .map_err(|_| PasswordErr::Mismatch)
}

/// Length of the Better Auth salt in hex (16 random bytes).
const BETTER_AUTH_SALT_HEX: usize = 32;
/// Length of the Better Auth key in hex (`dkLen` 64).
const BETTER_AUTH_KEY_HEX: usize = 128;

/// Better Auth `"<salt hex>:<key hex>"` to a scrypt PHC (`ln=14,r=16,p=1`). The salt Better Auth
/// uses is the UTF-8 bytes of the hex text (not the 16 bytes it encodes), so the PHC carries
/// those 32 ASCII bytes in base64. The key is the 64 bytes of the hex. It does not run a hash.
pub fn better_auth_to_phc(text: &str) -> Result<String, PasswordErr> {
    use base64::Engine as _;
    let Some((salt, key)) = text.split_once(':') else {
        return Err(PasswordErr::InvalidHash);
    };
    let hex_ok = |part: &str, len: usize| part.len() == len && part.bytes().all(|b| b.is_ascii_hexdigit());
    if !hex_ok(salt, BETTER_AUTH_SALT_HEX) || !hex_ok(key, BETTER_AUTH_KEY_HEX) {
        return Err(PasswordErr::InvalidHash);
    }
    let mut key_bytes = Vec::with_capacity(BETTER_AUTH_KEY_HEX / 2);
    for i in (0..key.len()).step_by(2) {
        let byte = u8::from_str_radix(&key[i..i + 2], 16).map_err(|_| PasswordErr::InvalidHash)?;
        key_bytes.push(byte);
    }
    let b64 = base64::engine::general_purpose::STANDARD_NO_PAD;
    let phc = format!(
        "$scrypt$ln=14,r=16,p=1${}${}",
        b64.encode(salt.as_bytes()),
        b64.encode(&key_bytes)
    );
    inspect_scrypt(&phc)?;
    Ok(phc)
}

/// What the import accepts as `phc`: an argon2id that passes [`inspect_phc`] or a scrypt that passes
/// [`inspect_scrypt`]. It does not compute any hash.
pub fn check_import_phc(phc: &str) -> Result<(), PasswordErr> {
    match inspect_phc(phc) {
        Ok(_) => Ok(()),
        Err(PasswordErr::NotArgon2id) => inspect_scrypt(phc).map(|_| ()),
        Err(err) => Err(err),
    }
}

fn hash_scrypt_blocking(password: &str) -> Result<String, PasswordErr> {
    let params = scrypt::Params::new(10, 8, 1, 32).map_err(|_| PasswordErr::Internal)?;
    let mut salt_bytes = [0u8; 16];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut salt_bytes);
    let salt = SaltString::encode_b64(&salt_bytes).map_err(|_| PasswordErr::Internal)?;
    let hash = scrypt::Scrypt
        .hash_password_customized(password.as_bytes(), Some(scrypt::ALG_ID), None, params, &salt)
        .map_err(|_| PasswordErr::Internal)?;
    let phc = hash.to_string();
    inspect_scrypt(&phc)?;
    Ok(phc)
}

const DUMMY_PASSWORD: &str = "vitral-auth-dummy";
const DUMMY_OTHER: &str = "vitral-auth-other";

async fn dummy_phc() -> Result<String, PasswordErr> {
    if let Some(phc) = DUMMY.get() {
        return Ok(phc.clone());
    }
    let created = hash_password(DUMMY_PASSWORD).await?;
    match DUMMY.set(created.clone()) {
        Ok(()) => Ok(created),
        Err(_) => DUMMY.get().cloned().ok_or(PasswordErr::Internal),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lock() -> &'static tokio::sync::Mutex<()> {
        static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
    }

    #[test]
    fn cap_covers_slots() {
        assert_eq!(ARGON2_MEMORY_KIB, 19 * 1024);
        assert_eq!(ARGON2_TIME_COST, 2);
        assert_eq!(ARGON2_PARALLELISM, 1);
        assert_eq!(ARGON2_VERSION, 0x13);
        assert_eq!(PARAMS_ID, "argon2id-v19-m19456-t2-p1");
        assert_eq!(MAX_CONCURRENT, 2);
        assert!(MAX_CONCURRENT as u32 * ARGON2_MEMORY_KIB <= MEMORY_CAP_KIB);
        assert_eq!(MEMORY_CAP_KIB, 38912);
        assert_eq!(MIN_PASSWORD_CHARS, 10);
    }

    #[tokio::test]
    async fn length_rejects_without_using_a_slot() {
        let _guard = lock().lock().await;
        assert_eq!(hash_password("short").await.unwrap_err(), PasswordErr::TooShort);
        assert_eq!("passwörd12".chars().count(), 10);
        let long = "ñ".repeat(600);
        assert!(long.chars().count() >= MIN_PASSWORD_CHARS);
        assert!(long.len() > MAX_PASSWORD_BYTES);
        assert_eq!(hash_password(&long).await.unwrap_err(), PasswordErr::TooLong);
        assert_eq!(hashes_in_flight(), 0);
    }

    #[tokio::test]
    async fn n_fit_and_next_waits() {
        let _guard = lock().lock().await;
        reset_in_flight_peak();
        assert_eq!(hashes_in_flight(), 0);
        let entered = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut tasks = Vec::new();
        for _ in 0..MAX_CONCURRENT + 1 {
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            tasks.push(tokio::spawn(async move {
                run_in_hash_pool(move || {
                    entered.fetch_add(1, Ordering::SeqCst);
                    while !release.load(Ordering::SeqCst) {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Ok::<(), PasswordErr>(())
                })
                .await
                .unwrap();
            }));
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while entered.load(Ordering::SeqCst) < MAX_CONCURRENT {
            assert!(std::time::Instant::now() < deadline, "the slots did not fill");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        assert_eq!(entered.load(Ordering::SeqCst), MAX_CONCURRENT);
        assert_eq!(in_flight_peak(), MAX_CONCURRENT);
        assert_eq!(hashes_in_flight(), MAX_CONCURRENT);
        release.store(true, Ordering::SeqCst);
        for task in tasks {
            task.await.unwrap();
        }
        assert!(in_flight_peak() <= MAX_CONCURRENT);
        assert_eq!(hashes_in_flight(), 0);
    }

    #[tokio::test]
    async fn new_hash_verifies_and_others_do_not() {
        let _guard = lock().lock().await;
        reset_in_flight_peak();
        let password = "test-password";
        let phc = hash_password(password).await.unwrap();
        assert!(phc.starts_with("$argon2id$v=19$"), "unexpected phc");
        assert!(phc.contains("m=19456"), "unexpected phc");
        assert!(phc.contains("t=2"), "unexpected phc");
        assert!(phc.contains("p=1"), "unexpected phc");
        assert!(!needs_rehash(&phc));
        verify_password(password, &phc).await.unwrap();
        assert_eq!(
            verify_password("another-password", &phc).await.unwrap_err(),
            PasswordErr::Mismatch
        );
        let low = phc.replacen("m=19456", "m=4096", 1);
        assert!(needs_rehash(&low));
        assert_eq!(verify_password(password, &low).await.unwrap_err(), PasswordErr::Mismatch);
        let huge = phc.replacen("m=19456", "m=65536", 1);
        assert!(needs_rehash(&huge));
        assert_eq!(verify_password(password, &huge).await.unwrap_err(), PasswordErr::Unsupported);
        let slow = phc.replacen("t=2", "t=99", 1);
        assert_eq!(verify_password(password, &slow).await.unwrap_err(), PasswordErr::Unsupported);
        assert!(needs_rehash("$scrypt$ln=15,r=16,p=1$c29tZXNhbHQ$aGFzaA"));
        assert_eq!(
            verify_password(password, "$scrypt$ln=15,r=16,p=1$c29tZXNhbHQ$aGFzaA").await.unwrap_err(),
            PasswordErr::Unsupported
        );
        assert_eq!(hashes_in_flight(), 0);
        assert_eq!(verify_password(password, "not-a-phc").await.unwrap_err(), PasswordErr::InvalidHash);
        verify_dummy().await.unwrap();
        verify_dummy().await.unwrap();
        assert!(in_flight_peak() <= MAX_CONCURRENT);
        assert_eq!(hashes_in_flight(), 0);
    }

    #[test]
    fn imported_scrypt_is_capped_before_running() {
        let salt = "AAAAAAAAAAAAAAAAAAAAAA";
        let hash = "AAAAAAAAAAAAAAAAAAAAAA";
        let inside = format!("$scrypt$ln=16,r=1,p=1${salt}${hash}");
        assert!(inspect_scrypt(&inside).is_ok(), "ln=16,r=1 fits");
        assert_eq!(inspect_scrypt(&inside), Ok(1), "8 MiB is one slot");
        let m5_cap = format!("$scrypt$ln=14,r=8,p=1${salt}${hash}");
        assert_eq!(inspect_scrypt(&m5_cap), Ok(1), "16 MiB fits in one slot");
        let better_auth = format!("$scrypt$ln=14,r=16,p=1${salt}${hash}");
        assert_eq!(inspect_scrypt(&better_auth), Ok(2), "32 MiB takes both slots");
        let same_work = format!("$scrypt$ln=15,r=8,p=1${salt}${hash}");
        assert_eq!(inspect_scrypt(&same_work), Ok(2), "ln=15,r=8 has the work of the cap");
        let slow = format!("$scrypt$ln=14,r=16,p=2${salt}${hash}");
        assert_eq!(inspect_scrypt(&slow).unwrap_err(), PasswordErr::Unsupported);
        let fat = format!("$scrypt$ln=15,r=16,p=1${salt}${hash}");
        assert_eq!(inspect_scrypt(&fat).unwrap_err(), PasswordErr::Unsupported);
        let wide = format!("$scrypt$ln=12,r=128,p=1${salt}${hash}");
        assert_eq!(inspect_scrypt(&wide).unwrap_err(), PasswordErr::Unsupported, "64 MiB exceeds the cap");
        let versioned = format!("$scrypt$v=1$ln=10,r=8,p=1${salt}${hash}");
        assert_eq!(inspect_scrypt(&versioned).unwrap_err(), PasswordErr::Unsupported);
        let defaults = format!("$scrypt$${salt}${hash}");
        assert!(inspect_scrypt(&defaults).is_err());
        let short_salt = format!("$scrypt$ln=10,r=8,p=1$c2FsdA${hash}");
        assert_eq!(inspect_scrypt(&short_salt).unwrap_err(), PasswordErr::InvalidHash);
        assert_eq!(inspect_scrypt("$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHQ$aGFzaA").unwrap_err(), PasswordErr::NotArgon2id);
    }

    #[tokio::test]
    async fn scrypt_within_cap_verifies_and_needs_rehash() {
        let _guard = lock().lock().await;
        let password = "imported-password";
        let phc = scrypt_phc_for_test(password).await.unwrap();
        assert!(phc.starts_with("$scrypt$ln=10,r=8,p=1$"), "unexpected scrypt phc");
        assert!(needs_rehash(&phc));
        verify_password(password, &phc).await.unwrap();
        assert_eq!(
            verify_password("another-password", &phc).await.unwrap_err(),
            PasswordErr::Mismatch
        );
        assert_eq!(hashes_in_flight(), 0);
    }

    #[test]
    fn better_auth_converts_to_phc_without_hashing() {
        let salt = "0123456789abcdef0123456789abcdef";
        let key = "ab".repeat(64);
        let phc = better_auth_to_phc(&format!("{salt}:{key}")).unwrap();
        assert!(phc.starts_with("$scrypt$ln=14,r=16,p=1$"), "unexpected phc");
        let parsed = PasswordHash::new(&phc).unwrap();
        let mut buf = [0u8; 64];
        let decoded = parsed.salt.unwrap().decode_b64(&mut buf).unwrap();
        assert_eq!(decoded, salt.as_bytes(), "the salt is the bytes of the hex text");
        assert_eq!(parsed.hash.unwrap().as_bytes(), vec![0xab; 64].as_slice());
        assert_eq!(check_import_phc(&phc), Ok(()));
        for bad in [
            String::new(),
            salt.to_string(),
            format!("{salt}{key}"),
            format!("{}:{key}", &salt[..30]),
            format!("{salt}:{}", &key[..126]),
            format!("{salt}:{}zz", &key[..126]),
            format!("{salt}:{key}:{key}"),
        ] {
            assert_eq!(better_auth_to_phc(&bad).unwrap_err(), PasswordErr::InvalidHash);
        }
        assert_eq!(check_import_phc("not-a-phc").unwrap_err(), PasswordErr::InvalidHash);
        assert_eq!(
            check_import_phc("$scrypt$ln=15,r=16,p=1$c29tZXNhbHRzYWx0$aGFzaGhhc2hoYXNoaGFzaA").unwrap_err(),
            PasswordErr::Unsupported
        );
    }

    /// scrypt hash of the NFKC text with the Better Auth salt, without going through the pool.
    fn better_auth_hash(password: &str, salt_hex: &str) -> String {
        let params = scrypt::Params::new(14, 16, 1, 64).unwrap();
        let mut out = [0u8; 64];
        scrypt::scrypt(password.as_bytes(), salt_hex.as_bytes(), &params, &mut out).unwrap();
        let hex: String = out.iter().map(|byte| format!("{byte:02x}")).collect();
        format!("{salt_hex}:{hex}")
    }

    #[tokio::test]
    async fn better_auth_scrypt_verifies_with_nfkc_and_two_slots() {
        let _guard = lock().lock().await;
        reset_in_flight_peak();
        let salt = "00112233445566778899aabbccddeeff";
        // `ﬁ` (U+FB01) is `fi` in NFKC: Better Auth hashes the normalized form.
        let stored = better_auth_hash("fine-test-password", salt);
        let phc = better_auth_to_phc(&stored).unwrap();
        assert!(needs_rehash(&phc));
        verify_password("fine-test-password", &phc).await.unwrap();
        verify_password("\u{fb01}ne-test-password", &phc).await.unwrap();
        assert_eq!(
            verify_password("fine-test-password2", &phc).await.unwrap_err(),
            PasswordErr::Mismatch
        );
        assert_eq!(in_flight_peak(), 1, "a two-slot hash counts as one");
        assert_eq!(hashes_in_flight(), 0);
    }

    #[tokio::test]
    async fn generic_scrypt_verifies_raw_bytes_before_nfkc() {
        let _guard = lock().lock().await;
        // A system that does not normalize: the hash is of `ﬁ` (U+FB01) as is and of `e` + U+0301.
        for raw in ["generic-\u{fb01}ne-password", "cafe\u{301}-not-normalized"] {
            let phc = scrypt_phc_for_test(raw).await.unwrap();
            verify_password(raw, &phc).await.unwrap();
            let normalized: String = {
                use unicode_normalization::UnicodeNormalization;
                raw.nfkc().collect()
            };
            assert_ne!(normalized, raw);
            assert_eq!(
                verify_password(&normalized, &phc).await.unwrap_err(),
                PasswordErr::Mismatch,
                "the NFKC form is not the hashed one"
            );
        }
        assert_eq!(hashes_in_flight(), 0);
    }

    #[tokio::test]
    async fn better_auth_with_nfkc_accepts_decomposed_form() {
        let _guard = lock().lock().await;
        reset_in_flight_peak();
        let salt = "ffeeddccbbaa99887766554433221100";
        // Better Auth stored the NFKC form (precomposed `é`, U+00E9).
        let stored = better_auth_hash("caf\u{e9}-normalized", salt);
        let phc = better_auth_to_phc(&stored).unwrap();
        verify_password("caf\u{e9}-normalized", &phc).await.unwrap();
        verify_password("cafe\u{301}-normalized", &phc).await.unwrap();
        assert_eq!(
            verify_password("cafe-normalized", &phc).await.unwrap_err(),
            PasswordErr::Mismatch
        );
        assert_eq!(in_flight_peak(), 1, "the fallback runs in the same slot");
        assert_eq!(hashes_in_flight(), 0);
    }

    #[tokio::test]
    async fn two_taken_slots_make_the_third_wait() {
        let _guard = lock().lock().await;
        reset_in_flight_peak();
        let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let entered = Arc::new(AtomicUsize::new(0));
        let big = {
            let release = Arc::clone(&release);
            let entered = Arc::clone(&entered);
            tokio::spawn(async move {
                in_pool_slots(2, move || {
                    entered.fetch_add(1, Ordering::SeqCst);
                    while !release.load(Ordering::SeqCst) {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Ok::<(), PasswordErr>(())
                })
                .await
                .unwrap();
            })
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while entered.load(Ordering::SeqCst) < 1 {
            assert!(std::time::Instant::now() < deadline, "the large hash did not fit");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let third_in = Arc::new(AtomicUsize::new(0));
        let third = {
            let third_in = Arc::clone(&third_in);
            tokio::spawn(async move {
                run_in_hash_pool(move || {
                    third_in.fetch_add(1, Ordering::SeqCst);
                    Ok::<(), PasswordErr>(())
                })
                .await
                .unwrap();
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        assert_eq!(third_in.load(Ordering::SeqCst), 0, "the third waits for both permits");
        assert_eq!(hashes_in_flight(), 1);
        release.store(true, Ordering::SeqCst);
        big.await.unwrap();
        third.await.unwrap();
        assert_eq!(third_in.load(Ordering::SeqCst), 1);
        assert_eq!(hashes_in_flight(), 0);
    }
}

