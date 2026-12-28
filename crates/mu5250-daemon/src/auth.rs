//! 管理口令与持久会话。修改口令时一并注销旧会话。
use super::*;
use axum::http::HeaderMap;
use ring::{
    digest, pbkdf2,
    rand::{SecureRandom, SystemRandom},
};
use std::{
    collections::VecDeque, fmt::Write as _, fs, io::ErrorKind, num::NonZeroU32, path::Path,
    sync::Mutex as StdMutex,
};
use subtle::ConstantTimeEq;

const ROUNDS: NonZeroU32 = NonZeroU32::new(100_000).unwrap();
pub(crate) const SESSION_MAX_AGE_SECS: u64 = 30 * 24 * 3600;
const RENEW_THRESHOLD_SECS: u64 = 24 * 3600;
const MIN_VALID_UNIX: u64 = 1_700_000_000;
const MAX_SESSIONS: usize = 16;
const DEFAULT: &str = "mu5250";

#[derive(Clone, Copy)]
pub(crate) struct Token([u8; 32]);

impl Token {
    pub(crate) fn encode(self) -> String {
        hex::encode(self.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Session {
    token_hash: [u8; 32],
    expires_at: u64,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn token_hash(token: Token) -> [u8; 32] {
    let digest = digest::digest(&digest::SHA256, &token.0);
    let mut hash = [0; 32];
    hash.copy_from_slice(digest.as_ref());
    hash
}

fn parse_token(raw: &str) -> Option<Token> {
    let mut bytes = [0; 32];
    hex::decode_to_slice(raw, &mut bytes).ok()?;
    Some(Token(bytes))
}

fn parse_sessions(data: &str) -> Result<VecDeque<Session>> {
    let mut sessions = VecDeque::new();
    for line in data.lines() {
        let mut fields = line.split('$');
        ensure!(fields.next() == Some("sha256"), "会话文件格式错误");
        let mut token_hash = [0; 32];
        hex::decode_to_slice(fields.next().context("缺少会话摘要")?, &mut token_hash)?;
        let expires_at = fields
            .next()
            .context("缺少会话过期时间")?
            .parse::<u64>()
            .context("会话过期时间无效")?;
        ensure!(fields.next().is_none(), "会话文件格式错误");
        sessions.push_back(Session {
            token_hash,
            expires_at,
        });
    }
    Ok(sessions)
}

fn load_sessions(path: &Path, now: u64) -> VecDeque<Session> {
    let data = match fs::read_to_string(path) {
        Ok(data) => data,
        Err(e) if e.kind() == ErrorKind::NotFound => return VecDeque::new(),
        Err(e) => {
            tracing::warn!("读取会话文件失败，已清空历史会话，{e:#}");
            return VecDeque::new();
        }
    };
    let mut sessions = match parse_sessions(&data) {
        Ok(sessions) => sessions,
        Err(e) => {
            tracing::warn!("会话文件损坏，已清空历史会话，{e:#}");
            return VecDeque::new();
        }
    };
    if now >= MIN_VALID_UNIX {
        sessions.retain(|s| s.expires_at == 0 || s.expires_at > now);
    }
    while sessions.len() > MAX_SESSIONS {
        sessions.pop_front();
    }
    sessions
}

fn save_sessions(path: &Path, sessions: &VecDeque<Session>) -> Result<()> {
    let mut data = String::new();
    for session in sessions {
        let _ = writeln!(
            data,
            "sha256${}${}",
            hex::encode(session.token_hash),
            session.expires_at
        );
    }
    save_private(path, data.as_bytes())
}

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
    sessions_path: PathBuf,
    credentials: Mutex<Credentials>,
    default: std::sync::atomic::AtomicBool,
    sessions: StdMutex<VecDeque<Session>>,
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
        let sessions_path = path.with_file_name("admin_sessions");
        let sessions = load_sessions(&sessions_path, unix_now());
        Ok(Self {
            path,
            sessions_path,
            credentials: Mutex::new(Credentials {
                password,
                failures: 0,
                retry: None,
            }),
            default: default.into(),
            sessions: StdMutex::new(sessions),
        })
    }
    pub fn is_default(&self) -> bool {
        self.default.load(std::sync::atomic::Ordering::Relaxed)
    }
    pub fn valid(&self, token: Token) -> bool {
        self.valid_at(token, unix_now())
    }
    fn valid_at(&self, token: Token, now: u64) -> bool {
        let hash = token_hash(token);
        let mut sessions = self.sessions.lock().unwrap();
        let mut dirty = false;
        let mut matched = false;
        if now >= MIN_VALID_UNIX {
            let before = sessions.len();
            sessions.retain(|s| s.expires_at == 0 || s.expires_at > now);
            if sessions.len() != before {
                dirty = true;
            }
            for session in sessions.iter_mut() {
                if bool::from(session.token_hash.ct_eq(&hash)) {
                    matched = true;
                    if session.expires_at == 0
                        || session.expires_at.saturating_sub(now)
                            < SESSION_MAX_AGE_SECS - RENEW_THRESHOLD_SECS
                    {
                        session.expires_at = now.saturating_add(SESSION_MAX_AGE_SECS);
                        dirty = true;
                    }
                }
            }
        } else {
            for session in sessions.iter() {
                if bool::from(session.token_hash.ct_eq(&hash))
                    && (session.expires_at == 0 || session.expires_at > now)
                {
                    matched = true;
                }
            }
        }
        if dirty {
            if let Err(e) = save_sessions(&self.sessions_path, &sessions) {
                tracing::warn!("保存会话失败，{e:#}");
            }
        }
        matched
    }
    pub fn identify_cookie(&self, headers: &HeaderMap) -> Option<Token> {
        headers
            .get_all("cookie")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(';'))
            .filter_map(|v| v.trim().strip_prefix("mu5250_session="))
            .find_map(|s| {
                let token = parse_token(s)?;
                self.valid(token).then_some(token)
            })
    }
    pub fn identify(&self, headers: &HeaderMap) -> Option<Token> {
        let bearer = headers
            .get("authorization")
            .and_then(|s| s.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .and_then(parse_token)
            .filter(|&token| self.valid(token));
        bearer.or_else(|| self.identify_cookie(headers))
    }
    pub fn logout(&self, token: Token) {
        let hash = token_hash(token);
        let mut sessions = self.sessions.lock().unwrap();
        let before = sessions.len();
        sessions.retain(|s| !bool::from(s.token_hash.ct_eq(&hash)));
        if sessions.len() != before {
            if let Err(e) = save_sessions(&self.sessions_path, &sessions) {
                tracing::warn!("保存会话失败，{e:#}");
            }
        }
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
        let now = unix_now();
        let expires_at = if now >= MIN_VALID_UNIX {
            now.saturating_add(SESSION_MAX_AGE_SECS)
        } else {
            0
        };
        let session = Session {
            token_hash: token_hash(token),
            expires_at,
        };
        let mut sessions = self.sessions.lock().unwrap();
        if now >= MIN_VALID_UNIX {
            sessions.retain(|s| s.expires_at == 0 || s.expires_at > now);
        }
        while sessions.len() >= MAX_SESSIONS {
            sessions.pop_front();
        }
        sessions.push_back(session);
        if let Err(e) = save_sessions(&self.sessions_path, &sessions) {
            tracing::warn!("保存会话失败，{e:#}");
        }
        Ok(token.encode())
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
        let mut sessions = self.sessions.lock().unwrap();
        sessions.clear();
        if let Err(e) = save_sessions(&self.sessions_path, &sessions) {
            match fs::remove_file(&self.sessions_path) {
                Ok(()) => {}
                Err(remove_err) if remove_err.kind() == ErrorKind::NotFound => {}
                Err(remove_err) => {
                    tracing::warn!("清空会话文件失败，{e:#}；删除回退也失败，{remove_err}");
                    return Err(Failure::Internal);
                }
            }
        }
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
        let path = dir.path().join("admin_password");
        let sessions_path = dir.path().join("admin_sessions");
        let token = Token([1; 32]);
        let now = MIN_VALID_UNIX + 10_000;
        let expired = Session {
            token_hash: token_hash(token),
            expires_at: now - 1,
        };
        save_sessions(&sessions_path, &VecDeque::from([expired])).unwrap();

        let reloaded = Auth::load(path.clone()).unwrap();
        assert!(!reloaded.valid_at(token, now));

        reloaded.sessions.lock().unwrap().push_back(expired);
        assert!(!reloaded.valid_at(token, now));
        assert!(reloaded.sessions.lock().unwrap().is_empty());
        assert_eq!(fs::read_to_string(&sessions_path).unwrap(), "");
    }

    #[tokio::test]
    async fn persistent_sessions_survive_reload_and_hide_plaintext_token() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("admin_password");
        let sessions_path = dir.path().join("admin_sessions");
        let auth = Auth::load(path.clone()).unwrap();

        let raw = auth.login(DEFAULT.into()).await.unwrap();
        let token = parse_token(&raw).unwrap();
        assert_eq!(
            fs::metadata(&sessions_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let saved = fs::read_to_string(&sessions_path).unwrap();
        assert!(saved.starts_with("sha256$"));
        assert!(!saved.contains(&raw));

        let reloaded = Auth::load(path).unwrap();
        assert!(reloaded.valid(token));
    }

    #[tokio::test]
    async fn logout_and_password_change_revoke_persisted_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("admin_password");
        let auth = Auth::load(path.clone()).unwrap();

        let first = parse_token(&auth.login(DEFAULT.into()).await.unwrap()).unwrap();
        let second = parse_token(&auth.login(DEFAULT.into()).await.unwrap()).unwrap();

        auth.logout(first);
        let after_logout = Auth::load(path.clone()).unwrap();
        assert!(!after_logout.valid(first));
        assert!(after_logout.valid(second));

        after_logout
            .change(DEFAULT.into(), "new-strong-password".into())
            .await
            .unwrap();
        let after_change = Auth::load(path).unwrap();
        assert!(!after_change.valid(second));
    }

    #[test]
    fn sliding_renewal_and_unsynced_clock_anchoring() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("admin_password");
        let sessions_path = dir.path().join("admin_sessions");
        let auth = Auth::load(path).unwrap();

        let pending = Token([7; 32]);
        let pre_reboot = Token([8; 32]);
        let anchor_time = MIN_VALID_UNIX + 50_000;
        {
            let mut sessions = auth.sessions.lock().unwrap();
            sessions.push_back(Session {
                token_hash: token_hash(pending),
                expires_at: 0,
            });
            sessions.push_back(Session {
                token_hash: token_hash(pre_reboot),
                expires_at: anchor_time + SESSION_MAX_AGE_SECS,
            });
        }

        // 未完成 NTP 对时前不误踢未锚定或有效会话
        assert!(auth.valid_at(pending, 120));
        assert!(auth.valid_at(pre_reboot, 120));
        assert_eq!(auth.sessions.lock().unwrap()[0].expires_at, 0);

        // NTP 对时后，expires_at == 0 立即锚定并落盘
        assert!(auth.valid_at(pending, anchor_time));
        let anchored_expiry = anchor_time + SESSION_MAX_AGE_SECS;
        assert_eq!(auth.sessions.lock().unwrap()[0].expires_at, anchored_expiry);
        assert!(fs::read_to_string(&sessions_path)
            .unwrap()
            .contains(&format!("${anchored_expiry}\n")));

        // 24 小时内不触发续期
        let within_day = anchor_time + RENEW_THRESHOLD_SECS;
        assert!(auth.valid_at(pending, within_day));
        assert_eq!(auth.sessions.lock().unwrap()[0].expires_at, anchored_expiry);

        // 超过 24 小时后触发 30 天滑动续期并落盘
        let after_day = anchor_time + RENEW_THRESHOLD_SECS + 1;
        assert!(auth.valid_at(pending, after_day));
        let renewed_expiry = after_day + SESSION_MAX_AGE_SECS;
        assert_eq!(auth.sessions.lock().unwrap()[0].expires_at, renewed_expiry);
        assert!(fs::read_to_string(&sessions_path)
            .unwrap()
            .contains(&format!("${renewed_expiry}\n")));
    }

    #[test]
    fn corrupted_session_file_fails_closed_without_blocking_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("admin_password");
        let sessions_path = dir.path().join("admin_sessions");
        fs::write(&sessions_path, "corrupted-session-data\n").unwrap();

        let auth = Auth::load(path).unwrap();
        assert!(auth.sessions.lock().unwrap().is_empty());
        assert!(!auth.valid(Token([2; 32])));
    }

    #[test]
    fn load_truncates_sessions_to_max_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("admin_password");
        let sessions_path = dir.path().join("admin_sessions");
        let now = unix_now().max(MIN_VALID_UNIX + 100_000);
        let mut sessions = VecDeque::new();
        for i in 0..(MAX_SESSIONS + 4) {
            sessions.push_back(Session {
                token_hash: token_hash(Token([i as u8; 32])),
                expires_at: now + SESSION_MAX_AGE_SECS,
            });
        }
        save_sessions(&sessions_path, &sessions).unwrap();

        let loaded = load_sessions(&sessions_path, now);
        assert_eq!(loaded.len(), MAX_SESSIONS);
        assert_eq!(
            loaded.front().unwrap().token_hash,
            token_hash(Token([4; 32]))
        );
        assert_eq!(
            loaded.back().unwrap().token_hash,
            token_hash(Token([(MAX_SESSIONS + 3) as u8; 32]))
        );
        let auth = Auth::load(path).unwrap();
        assert!(!auth.valid_at(Token([0; 32]), now));
        assert!(!auth.valid_at(Token([3; 32]), now));
        assert!(auth.valid_at(Token([4; 32]), now));
        assert!(auth.valid_at(Token([(MAX_SESSIONS + 3) as u8; 32]), now));
    }
}
