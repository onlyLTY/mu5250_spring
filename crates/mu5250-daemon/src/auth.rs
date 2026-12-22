//! 管理口令与易失会话。修改口令时一并注销旧会话。
use super::*;
use axum::http::HeaderMap;
use ring::{
    pbkdf2,
    rand::{SecureRandom, SystemRandom},
};
use std::{
    collections::VecDeque, fs, io::ErrorKind, num::NonZeroU32, path::Path, sync::Mutex as StdMutex,
};
use subtle::ConstantTimeEq;

const ROUNDS: NonZeroU32 = NonZeroU32::new(100_000).unwrap();
const TTL: Duration = Duration::from_secs(12 * 3600);
const MAX_SESSIONS: usize = 16;
const DEFAULT: &str = "mu5250";

#[derive(Clone, Copy)]
pub(crate) struct Token([u8; 32]);

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("系统随机数不可用"))?;
    Ok(bytes)
}

#[derive(Clone, Copy)]
struct Password {
    salt: [u8; 16],
    hash: [u8; 32],
}
impl Password {
    fn new(password: &str) -> Result<Self> {
        let salt = random()?;
        let mut hash = [0; 32];
        pbkdf2::derive(
            pbkdf2::PBKDF2_HMAC_SHA256,
            ROUNDS,
            &salt,
            password.as_bytes(),
            &mut hash,
        );
        Ok(Self { salt, hash })
    }
    fn verify(&self, input: &str) -> bool {
        pbkdf2::verify(
            pbkdf2::PBKDF2_HMAC_SHA256,
            ROUNDS,
            &self.salt,
            input.as_bytes(),
            &self.hash,
        )
        .is_ok()
    }
    fn read(path: &Path) -> Result<Option<Self>> {
        let data = match fs::read_to_string(path) {
            Ok(data) => data,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let mut fields = data.trim().split('$');
        ensure!(
            fields.next() == Some("pbkdf2-sha256")
                && fields.next().and_then(|v| v.parse().ok()) == Some(ROUNDS),
            "口令文件格式错误"
        );
        let mut salt = [0; 16];
        let mut hash = [0; 32];
        hex::decode_to_slice(fields.next().context("缺少盐值")?, &mut salt)?;
        hex::decode_to_slice(fields.next().context("缺少口令摘要")?, &mut hash)?;
        ensure!(fields.next().is_none(), "口令文件格式错误");
        Ok(Some(Self { salt, hash }))
    }
    fn save(&self, path: &Path) -> Result<()> {
        let data = format!(
            "pbkdf2-sha256${}${}${}\n",
            ROUNDS,
            hex::encode(self.salt),
            hex::encode(self.hash)
        );
        save_private(path, data.as_bytes())
    }
}
struct Credentials {
    password: Password,
    failures: u32,
    retry: Option<Instant>,
}

pub(crate) struct Auth {
    path: PathBuf,
    credentials: Mutex<Credentials>,
    default: std::sync::atomic::AtomicBool,
    sessions: StdMutex<VecDeque<(Token, Instant)>>,
}

#[derive(Debug)]
pub(crate) enum Failure {
    Invalid,
    Throttled,
    Weak,
    Internal,
}
impl Auth {
    pub fn load(path: PathBuf) -> Result<Self> {
        let password = Password::read(&path)?;
        let default = password.is_none();
        let password = match password {
            Some(p) => p,
            None => Password::new(DEFAULT)?,
        };
        Ok(Self {
            path,
            credentials: Mutex::new(Credentials {
                password,
                failures: 0,
                retry: None,
            }),
            default: default.into(),
            sessions: StdMutex::default(),
        })
    }
    pub fn is_default(&self) -> bool {
        self.default.load(std::sync::atomic::Ordering::Relaxed)
    }
    pub fn valid(&self, token: Token) -> bool {
        self.sessions
            .lock()
            .unwrap()
            .iter()
            .any(|(key, created)| bool::from(key.0.ct_eq(&token.0)) && created.elapsed() < TTL)
    }
    pub fn identify(&self, headers: &HeaderMap) -> Option<Token> {
        let bearer = headers
            .get("authorization")
            .and_then(|s| s.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        let cookies = headers
            .get_all("cookie")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(';'))
            .filter_map(|v| v.trim().strip_prefix("mu5250_session="));
        bearer.into_iter().chain(cookies).find_map(|s| {
            let mut bytes = [0; 32];
            hex::decode_to_slice(s, &mut bytes).ok()?;
            let token = Token(bytes);
            self.valid(token).then_some(token)
        })
    }
    pub fn logout(&self, token: Token) {
        self.sessions
            .lock()
            .unwrap()
            .retain(|(key, _)| !bool::from(key.0.ct_eq(&token.0)));
    }
    // 串行校验，避免并发错误请求绕过退避。耗时哈希和闪存写入交给阻塞线程。
    async fn check(
        &self,
        input: String,
    ) -> Result<tokio::sync::MutexGuard<'_, Credentials>, Failure> {
        let mut credentials = self.credentials.lock().await;
        if credentials.retry.is_some_and(|t| t > Instant::now()) {
            return Err(Failure::Throttled);
        }
        let saved = credentials.password;
        if !tokio::task::spawn_blocking(move || saved.verify(&input))
            .await
            .map_err(|_| Failure::Internal)?
        {
            let delay = Duration::from_millis(250 << credentials.failures.min(5));
            credentials.failures = credentials.failures.saturating_add(1);
            credentials.retry = Some(Instant::now() + delay);
            return Err(Failure::Invalid);
        }
        credentials.failures = 0;
        credentials.retry = None;
        Ok(credentials)
    }
    pub async fn login(&self, input: String) -> Result<String, Failure> {
        let _guard = self.check(input).await?;
        let token = Token(random().map_err(|_| Failure::Internal)?);
        let mut sessions = self.sessions.lock().unwrap();
        if sessions.len() >= MAX_SESSIONS {
            sessions.pop_front();
        }
        sessions.push_back((token, Instant::now()));
        Ok(hex::encode(token.0))
    }
    pub async fn change(&self, current: String, new: String) -> Result<(), Failure> {
        let mut credentials = self.check(current).await?;
        if new.trim().is_empty() || new == DEFAULT || new.len() > 1024 {
            return Err(Failure::Weak);
        }
        let path = self.path.clone();
        credentials.password = tokio::task::spawn_blocking(move || -> Result<Password> {
            let password = Password::new(&new)?;
            password.save(&path)?;
            Ok(password)
        })
        .await
        .map_err(|_| Failure::Internal)?
        .map_err(|_| Failure::Internal)?;
        self.default
            .store(false, std::sync::atomic::Ordering::Relaxed);
        self.sessions.lock().unwrap().clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    #[test]
    fn password_files_are_private_salted_and_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("admin_password");
        let first = Password::new("local password").unwrap();
        first.save(&path).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let second = Password::new("local password").unwrap();
        assert_ne!(first.salt, second.salt);
        assert_ne!(first.hash, second.hash);
        fs::write(&path, "damaged").unwrap();
        assert!(Auth::load(path).is_err());
    }
    #[tokio::test]
    async fn expired_sessions_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let auth = Auth::load(dir.path().join("admin_password")).unwrap();
        let token = Token([1; 32]);
        auth.sessions
            .lock()
            .unwrap()
            .push_back((token, Instant::now() - TTL));
        assert!(!auth.valid(token));
    }
}
