use crate::config::{AccountRecord, ensure_private_directory, load_accounts, write_private};
use crate::context7::{API_ATTEMPT_TIMEOUT, Context7, Error, Quota, Request};
use futures::future::{BoxFuture, FutureExt, Shared};
use reqwest::StatusCode;
use rmcp::model::{CallToolResult, ContentBlock};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, Semaphore};

const UPSTREAM_CONCURRENCY: usize = 4;
const ACCOUNT_COOLDOWN: Duration = Duration::from_secs(30);
const CACHE_TTL: Duration = Duration::from_secs(30 * 86_400);
// Reserve time after the broker's deadline for the loopback transport and MCP client.
const BROKER_TIMEOUT: Duration = Duration::from_secs(25);
pub(crate) const PROXY_TIMEOUT: Duration = Duration::from_secs(28);
type SharedCall = Shared<BoxFuture<'static, Option<CallToolResult>>>;

struct Account {
    record: AccountRecord,
    quota: Option<Quota>,
    cooldown_until: Option<SystemTime>,
}

impl Account {
    fn new(record: AccountRecord) -> Self {
        Self {
            record,
            quota: None,
            cooldown_until: None,
        }
    }

    fn available(&self, now: SystemTime) -> bool {
        !self.cooldown_until.is_some_and(|until| until > now)
    }

    fn usage(&self, now: SystemTime) -> f64 {
        self.quota
            .as_ref()
            .filter(|quota| quota.limit > 0 && quota.reset_at > now)
            .map(|quota| (quota.limit - quota.remaining) as f64 / quota.limit as f64)
            .unwrap_or(-1.0)
    }

    fn update_quota(&mut self, incoming: Option<Quota>) {
        let Some(incoming) = incoming else { return };
        match &mut self.quota {
            Some(current) if current.reset_at > incoming.reset_at => {}
            Some(current) if current.reset_at == incoming.reset_at => {
                current.limit = incoming.limit;
                current.remaining = current.remaining.min(incoming.remaining);
                current.blocked |= incoming.blocked;
            }
            _ => self.quota = Some(incoming),
        }
    }

    fn cool_until(&mut self, deadline: SystemTime) {
        self.cooldown_until = Some(
            self.cooldown_until
                .map_or(deadline, |current| current.max(deadline)),
        );
    }
}

#[derive(Default)]
struct Pool {
    accounts: Vec<Account>,
    next: usize,
    revision: u64,
}

impl Pool {
    fn replace(&mut self, records: Vec<AccountRecord>) {
        if self
            .accounts
            .iter()
            .map(|account| &account.record)
            .eq(&records)
        {
            return;
        }
        let next_account = self
            .accounts
            .get(self.next)
            .map(|account| account.record.clone());
        let mut previous: HashMap<_, _> = self
            .accounts
            .drain(..)
            .map(|account| (account.record.name.clone(), account))
            .collect();
        self.accounts = records
            .into_iter()
            .map(|record| match previous.remove(&record.name) {
                Some(account) if account.record == record => account,
                _ => Account::new(record),
            })
            .collect();
        self.next = self
            .accounts
            .iter()
            .position(|account| Some(&account.record) == next_account.as_ref())
            .unwrap_or(0);
        self.revision += 1;
    }

    fn account_mut(&mut self, record: &AccountRecord) -> Option<&mut Account> {
        self.accounts
            .iter_mut()
            .find(|account| &account.record == record)
    }

    fn order(&self, affinity: Option<&str>, now: SystemTime) -> Vec<usize> {
        let len = self.accounts.len();
        if len == 0 {
            return Vec::new();
        }
        let start = self.next % len;
        let mut order: Vec<_> = (0..len).collect();
        order.sort_by(|left, right| {
            let left_account = &self.accounts[*left];
            let right_account = &self.accounts[*right];
            (affinity == Some(right_account.record.name.as_str()))
                .cmp(&(affinity == Some(left_account.record.name.as_str())))
                .then_with(|| left_account.usage(now).total_cmp(&right_account.usage(now)))
                .then_with(|| ((*left + len - start) % len).cmp(&((*right + len - start) % len)))
        });
        order
    }

    fn advance(&mut self) {
        if !self.accounts.is_empty() {
            self.next = (self.next + 1) % self.accounts.len();
        }
    }

    fn ranked_records(&self, affinity: Option<&str>) -> Vec<AccountRecord> {
        self.order(affinity, SystemTime::now())
            .into_iter()
            .map(|index| self.accounts[index].record.clone())
            .collect()
    }
}

pub(crate) struct Broker {
    accounts_path: PathBuf,
    context7: Context7,
    cache: Cache,
    semaphore: Semaphore,
    reload: Mutex<()>,
    pool: StdMutex<Pool>,
    inflight: StdMutex<HashMap<(String, u64), SharedCall>>,
}

impl Broker {
    pub(crate) fn new(
        accounts_path: PathBuf,
        context7: Context7,
        cache_path: impl Into<PathBuf>,
    ) -> io::Result<Arc<Self>> {
        let records = load_accounts(&accounts_path)?;
        if records.is_empty() {
            return Err(io::Error::other("No accounts configured. Run accounts add"));
        }
        let mut pool = Pool::default();
        pool.replace(records);
        Ok(Arc::new(Self {
            accounts_path,
            context7,
            cache: Cache::new(cache_path, CACHE_TTL)?,
            semaphore: Semaphore::new(UPSTREAM_CONCURRENCY),
            reload: Mutex::new(()),
            pool: StdMutex::new(pool),
            inflight: StdMutex::new(HashMap::new()),
        }))
    }

    async fn refresh_accounts(&self) -> io::Result<u64> {
        // Serialize refreshes without holding the pool lock during filesystem I/O.
        let _reload = self.reload.lock().await;
        let path = self.accounts_path.clone();
        let records = tokio::task::spawn_blocking(move || load_accounts(&path))
            .await
            .expect("accounts reload task panicked")?;
        let mut pool = self.pool.lock().expect("account pool mutex poisoned");
        pool.replace(records);
        Ok(pool.revision)
    }

    pub(crate) async fn call(self: &Arc<Self>, request: Request) -> CallToolResult {
        let deadline = tokio::time::Instant::now() + BROKER_TIMEOUT;
        tokio::time::timeout_at(deadline, self.shared_call(request, deadline))
            .await
            .unwrap_or_else(|_| deadline_error())
    }

    async fn shared_call(
        self: &Arc<Self>,
        request: Request,
        deadline: tokio::time::Instant,
    ) -> CallToolResult {
        let hash = Cache::request_hash(&request);
        loop {
            let revision = match self.refresh_accounts().await {
                Ok(revision) => revision,
                Err(error) => {
                    return broker_error(format!("Cannot load Context7 accounts: {error}"));
                }
            };
            if let Some(result) = self
                .producer((hash.clone(), revision), request.clone(), deadline)
                .await
            {
                return result;
            }
            // Retry after an account change or an earlier producer's deadline.
            if tokio::time::Instant::now() >= deadline {
                return deadline_error();
            }
        }
    }

    fn producer(
        self: &Arc<Self>,
        request_key: (String, u64),
        request: Request,
        deadline: tokio::time::Instant,
    ) -> SharedCall {
        let mut inflight = self.inflight.lock().expect("in-flight mutex poisoned");
        if let Some(shared) = inflight.get(&request_key) {
            return shared.clone();
        }
        let broker = Arc::downgrade(self);
        let key = request_key.clone();
        let shared = async move {
            let broker = broker.upgrade()?;
            let result = std::panic::AssertUnwindSafe(tokio::time::timeout_at(
                deadline,
                broker.call_uncached(&key.0, key.1, request),
            ))
            .catch_unwind()
            .await;
            // Drop this entry before publishing the result so waiters can retry.
            broker
                .inflight
                .lock()
                .expect("in-flight mutex poisoned")
                .remove(&key);
            match result {
                Ok(result) => result.ok().flatten(),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
        .boxed()
        .shared();
        inflight.insert(request_key, shared.clone());
        // Drive the producer even if all waiters cancel.
        tokio::spawn(shared.clone());
        shared
    }

    async fn call_uncached(
        &self,
        request_key: &str,
        revision: u64,
        request: Request,
    ) -> Option<CallToolResult> {
        let cache = self.cache.clone();
        let subject = request.subject().to_owned();
        let affinity = tokio::task::spawn_blocking(move || cache.affinity(&subject))
            .await
            .expect("cache read task panicked");
        let lookup = {
            let pool = self.pool.lock().expect("account pool mutex poisoned");
            if pool.revision != revision {
                return None;
            }
            pool.ranked_records(affinity.as_deref())
        };

        let cache = self.cache.clone();
        let cache_key = request_key.to_owned();
        let subject = request.subject().to_owned();
        let cached_affinity = affinity.clone();
        if let Some(result) = tokio::task::spawn_blocking(move || {
            for AccountRecord {
                name: account,
                api_key,
            } in lookup
            {
                if let Some(result) = cache.result(&cache_key, &api_key) {
                    if cached_affinity.as_deref() != Some(&account)
                        && let Err(error) = cache.set_affinity(&subject, &account)
                    {
                        eprintln!("warning: failed to restore affinity cache: {error}");
                    }
                    return Some(result);
                }
            }
            None
        })
        .await
        .expect("cache lookup task panicked")
        {
            return Some(result);
        }

        let mut candidates = {
            let mut pool = self.pool.lock().expect("account pool mutex poisoned");
            if pool.revision != revision {
                return None;
            }
            let candidates = pool.ranked_records(affinity.as_deref()).into_iter();
            pool.advance();
            candidates
        };

        let mut shared_failures = 0;
        let mut last_error = None;
        while candidates.len() > 0 {
            let permit = self
                .semaphore
                .acquire()
                .await
                .expect("broker never closes its semaphore");
            if let Err(error) = self.refresh_accounts().await {
                return Some(broker_error(format!(
                    "Cannot load Context7 accounts: {error}"
                )));
            }
            let record = {
                let mut pool = self.pool.lock().expect("account pool mutex poisoned");
                // Retry through the in-flight map for the new revision so all
                // callers share one producer for the replacement credentials.
                if pool.revision != revision {
                    return None;
                }
                let now = SystemTime::now();
                candidates.find(|record| {
                    pool.account_mut(record)
                        .is_some_and(|account| account.available(now))
                })
            };
            let Some(record) = record else { break };
            let response = tokio::time::timeout(
                API_ATTEMPT_TIMEOUT,
                self.context7.call(&record.api_key, &request),
            )
            .await
            .unwrap_or_else(|_| Err(Error::Network("Context7 upstream attempt timed out".into())));
            drop(permit);
            let shared_error = match response {
                Ok(response) => {
                    let account_failure = matches!(
                        response.status,
                        StatusCode::UNAUTHORIZED
                            | StatusCode::PAYMENT_REQUIRED
                            | StatusCode::FORBIDDEN
                            | StatusCode::TOO_MANY_REQUESTS
                    );
                    if let Some(account) = self
                        .pool
                        .lock()
                        .expect("account pool mutex poisoned")
                        .account_mut(&record)
                    {
                        account.update_quota(response.quota.clone());
                        if account_failure {
                            account.cool_until(
                                if response.status == StatusCode::TOO_MANY_REQUESTS {
                                    retry_deadline(account.quota.as_ref(), response.retry_after)
                                } else {
                                    SystemTime::now() + ACCOUNT_COOLDOWN
                                },
                            );
                        }
                    }

                    if response.status == StatusCode::OK {
                        if response.result.is_error != Some(true) {
                            let cache = self.cache.clone();
                            let cache_key = request_key.to_owned();
                            let AccountRecord {
                                name: account_name,
                                api_key,
                            } = record;
                            let cached_result = response.result.clone();
                            let libraries: Vec<_> = std::iter::once(request.subject().to_owned())
                                .chain(response.libraries)
                                .collect();
                            tokio::task::spawn_blocking(move || {
                                if let Err(error) =
                                    cache.set_result(&cache_key, &api_key, &cached_result)
                                {
                                    eprintln!("warning: failed to write result cache: {error}");
                                }
                                for library in libraries {
                                    if let Err(error) = cache.set_affinity(&library, &account_name)
                                    {
                                        eprintln!(
                                            "warning: failed to write affinity cache: {error}"
                                        );
                                    }
                                }
                            })
                            .await
                            .expect("cache write task panicked");
                        }
                        return Some(response.result);
                    }
                    if account_failure {
                        last_error = Some(result_text(&response.result));
                        continue;
                    }
                    if response.status != StatusCode::REQUEST_TIMEOUT
                        && response.status.as_u16() != 425
                        && !response.status.is_server_error()
                    {
                        return Some(response.result);
                    }
                    result_text(&response.result)
                }
                Err(Error::Network(message) | Error::Response(message)) => message,
            };
            shared_failures += 1;
            if shared_failures == 2 {
                return Some(broker_error(format!(
                    "Context7 request failed after two account attempts: {shared_error}"
                )));
            }
            last_error = Some(shared_error);
        }
        Some(broker_error(last_error.unwrap_or_else(|| {
            "No Context7 accounts are currently available.".to_owned()
        })))
    }
}

pub(crate) fn fingerprint(api_key: &str) -> String {
    sha256_hex(api_key.as_bytes())[..12].to_owned()
}

fn result_text(result: &CallToolResult) -> String {
    result
        .content
        .first()
        .and_then(|content| content.as_text())
        .map(|text| text.text.clone())
        .unwrap_or_else(|| "Context7 request failed.".to_owned())
}

fn broker_error(message: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(format!(
        "[context7-account-broker] {}",
        message.into()
    ))])
}

fn deadline_error() -> CallToolResult {
    broker_error(format!(
        "Context7 request exceeded the broker's {}-second deadline.",
        BROKER_TIMEOUT.as_secs()
    ))
}

fn retry_deadline(quota: Option<&Quota>, retry_after: Option<Duration>) -> SystemTime {
    let now = SystemTime::now();
    if let Some(deadline) = retry_after.and_then(|duration| now.checked_add(duration)) {
        return deadline;
    }
    let seconds = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let next_day = UNIX_EPOCH + Duration::from_secs((seconds / 86_400 + 1) * 86_400);
    quota
        .map(|quota| std::cmp::min(quota.reset_at, next_day))
        .unwrap_or(next_day)
}

#[derive(Clone)]
struct Cache {
    root: PathBuf,
    ttl: Duration,
}

impl Cache {
    fn new(root: impl Into<PathBuf>, ttl: Duration) -> io::Result<Self> {
        let root = root.into();
        ensure_private_directory(&root)?;
        let cache = Self { root, ttl };
        cache.cleanup()?;
        Ok(cache)
    }

    fn request_hash(request: &Request) -> String {
        sha256_hex(&serde_json::to_vec(&(1, request)).expect("requests serialize"))
    }

    fn result(&self, request: &str, api_key: &str) -> Option<CallToolResult> {
        let path = self.root.join(format!(
            "result-{request}-{}.json",
            sha256_hex(api_key.as_bytes())
        ));
        let bytes = self.read(&path)?;
        match serde_json::from_slice(&bytes) {
            Ok(result) => Some(result),
            Err(error) => {
                eprintln!(
                    "warning: ignoring corrupt cache file {}: {error}",
                    path.display()
                );
                None
            }
        }
    }

    fn set_result(&self, request: &str, api_key: &str, result: &CallToolResult) -> io::Result<()> {
        write_private(
            &self.root.join(format!(
                "result-{request}-{}.json",
                sha256_hex(api_key.as_bytes())
            )),
            &serde_json::to_vec(result).map_err(io::Error::other)?,
        )
    }

    fn affinity(&self, library: &str) -> Option<String> {
        let path = self.affinity_path(library);
        let bytes = self.read(&path)?;
        match serde_json::from_slice(&bytes) {
            Ok(account) => Some(account),
            Err(error) => {
                eprintln!(
                    "warning: ignoring corrupt cache file {}: {error}",
                    path.display()
                );
                None
            }
        }
    }

    fn set_affinity(&self, library: &str, account: &str) -> io::Result<()> {
        write_private(
            &self.affinity_path(library),
            &serde_json::to_vec(account).map_err(io::Error::other)?,
        )
    }

    fn affinity_path(&self, library: &str) -> PathBuf {
        self.root.join(format!(
            "affinity-{}.json",
            sha256_hex(library.to_lowercase().as_bytes())
        ))
    }

    fn read(&self, path: &Path) -> Option<Vec<u8>> {
        let metadata = match fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
            Err(error) => {
                eprintln!(
                    "warning: cannot read cache metadata {}: {error}",
                    path.display()
                );
                return None;
            }
        };
        match metadata.modified().and_then(|modified| {
            modified
                .elapsed()
                .map_err(|error| io::Error::other(error.to_string()))
        }) {
            Ok(age) if age < self.ttl => {}
            Ok(_) => {
                return None;
            }
            Err(error) => {
                eprintln!(
                    "warning: invalid cache timestamp {}: {error}",
                    path.display()
                );
                return None;
            }
        }
        match fs::read(path) {
            Ok(bytes) => Some(bytes),
            Err(error) => {
                eprintln!(
                    "warning: cannot read cache file {}: {error}",
                    path.display()
                );
                None
            }
        }
    }

    fn cleanup(&self) -> io::Result<()> {
        for entry in fs::read_dir(&self.root)? {
            let path = entry?.path();
            if path.is_file() && broker_cache_name(&path) && self.read(&path).is_none() {
                remove_cache_file(&path);
            }
        }
        Ok(())
    }
}

fn broker_cache_name(path: &Path) -> bool {
    let Some(name) = path.file_stem().and_then(|name| name.to_str()) else {
        return false;
    };
    let hash = |value: &str| {
        value.len() == 64
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    };
    name.strip_prefix("affinity-").is_some_and(hash)
        || name
            .strip_prefix("result-")
            .and_then(|value| value.split_once('-'))
            .is_some_and(|(request, account)| hash(request) && hash(account))
}

fn remove_cache_file(path: &Path) {
    if !broker_cache_name(path) {
        return;
    }
    if let Err(error) = fs::remove_file(path)
        && error.kind() != io::ErrorKind::NotFound
    {
        eprintln!(
            "warning: cannot remove cache file {}: {error}",
            path.display()
        );
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context7::Upstream;
    use rmcp::model::ContentBlock;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    fn records(count: usize) -> Vec<AccountRecord> {
        (0..count)
            .map(|index| AccountRecord {
                name: format!("account-{index}"),
                api_key: format!("ctx7sk-{index}"),
            })
            .collect()
    }

    fn request(query: &str) -> Request {
        Request::Docs {
            query: query.to_owned(),
            library_id: "/x/y".to_owned(),
        }
    }

    fn success(text: &str) -> Upstream {
        Upstream {
            status: StatusCode::OK,
            result: CallToolResult::success(vec![ContentBlock::text(text)]),
            quota: None,
            retry_after: None,
            libraries: Vec::new(),
        }
    }

    fn broker(context7: Context7, count: usize, path: &Path) -> Arc<Broker> {
        let accounts_path = path.join("config/accounts.json");
        for record in records(count) {
            crate::config::add_account(&accounts_path, &record.name, &record.api_key).unwrap();
        }
        Broker::new(accounts_path, context7, path.join("cache")).unwrap()
    }

    #[tokio::test]
    async fn construction_is_offline_and_success_is_cached() {
        let directory = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let sender_calls = Arc::clone(&calls);
        let context7 = Context7::with_sender(move |_, _| {
            let calls = Arc::clone(&sender_calls);
            async move {
                calls.fetch_add(1, AtomicOrdering::SeqCst);
                Ok(success("docs"))
            }
        });
        let broker = broker(context7, 1, directory.path());
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(
            broker.call(request("q")).await.content[0]
                .as_text()
                .unwrap()
                .text,
            "docs"
        );
        let affinity = broker.cache.affinity_path("/x/y");
        fs::remove_file(&affinity).unwrap();
        while !broker.inflight.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
        broker.call(request("q")).await;
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(broker.cache.affinity("/x/y").as_deref(), Some("account-0"));
    }

    #[tokio::test]
    async fn account_failures_fail_over_but_shared_failures_do_not_poison_accounts() {
        let directory = tempfile::tempdir().unwrap();
        let calls = Arc::new(StdMutex::new(Vec::new()));
        let sender_calls = Arc::clone(&calls);
        let context7 = Context7::with_sender(move |key, request| {
            let calls = Arc::clone(&sender_calls);
            async move {
                calls.lock().unwrap().push(key.clone());
                if key == "ctx7sk-0"
                    && matches!(request, Request::Docs { ref query, .. } if query == "account")
                {
                    return Ok(Upstream {
                        status: StatusCode::PAYMENT_REQUIRED,
                        result: CallToolResult::error(vec![ContentBlock::text("spending limit")]),
                        quota: None,
                        retry_after: None,
                        libraries: Vec::new(),
                    });
                }
                if matches!(request, Request::Docs { ref query, .. } if query.starts_with("shared"))
                {
                    return Err(Error::Network("network down".to_owned()));
                }
                Ok(success("ok"))
            }
        });
        let broker = broker(context7, 3, directory.path());
        assert_eq!(
            broker.call(request("account")).await.content[0]
                .as_text()
                .unwrap()
                .text,
            "ok"
        );
        broker.call(request("shared-1")).await;
        broker.call(request("shared-2")).await;
        let calls = calls.lock().unwrap();
        assert_eq!(calls.iter().filter(|key| *key == "ctx7sk-0").count(), 1);
        assert_eq!(calls.len(), 6);
    }

    #[tokio::test]
    async fn account_changes_take_effect_without_restarting_or_reusing_removed_keys() {
        let directory = tempfile::tempdir().unwrap();
        let context7 = Context7::with_sender(|key, _| async move { Ok(success(&key)) });
        let broker = broker(context7, 1, directory.path());
        let accounts = &broker.accounts_path;

        assert_eq!(result_text(&broker.call(request("q")).await), "ctx7sk-0");
        crate::config::remove_account(accounts, "account-0").unwrap();
        let result = broker.call(request("q")).await;
        assert!(result_text(&result).contains("No Context7 accounts"));

        crate::config::add_account(accounts, "account-0", "ctx7sk-rotated").unwrap();
        assert_eq!(
            result_text(&broker.call(request("q")).await),
            "ctx7sk-rotated"
        );
        write_private(accounts, b"invalid json").unwrap();
        let result = broker.call(request("q")).await;
        assert!(result_text(&result).contains("Cannot load Context7 accounts"));
        fs::remove_file(accounts).unwrap();
        crate::config::add_account(accounts, "account-1", "ctx7sk-new").unwrap();
        assert_eq!(result_text(&broker.call(request("q")).await), "ctx7sk-new");
    }

    #[tokio::test(start_paused = true)]
    async fn slow_attempt_times_out_in_time_for_failover() {
        let directory = tempfile::tempdir().unwrap();
        let context7 = Context7::with_sender(|key, _| async move {
            if key == "ctx7sk-0" {
                std::future::pending::<()>().await;
            }
            Ok(success(&key))
        });
        let broker = broker(context7, 2, directory.path());
        let result = broker.call(request("q")).await;
        assert_eq!(result_text(&result), "ctx7sk-1");
    }

    #[tokio::test(start_paused = true)]
    async fn broker_deadline_bounds_the_semaphore_queue() {
        let directory = tempfile::tempdir().unwrap();
        let context7 = Context7::with_sender(|_, _| async { panic!("no permit was available") });
        let broker = broker(context7, 1, directory.path());
        let _permits = broker
            .semaphore
            .acquire_many(UPSTREAM_CONCURRENCY as u32)
            .await
            .unwrap();
        let result = broker.call(request("q")).await;
        assert_eq!(result_text(&result), result_text(&deadline_error()));
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_waiter_can_retry_after_the_shared_producer_expires() {
        let directory = tempfile::tempdir().unwrap();
        let broker = broker(
            Context7::with_sender(|_, _| async { Ok(success("done")) }),
            1,
            directory.path(),
        );
        let permits = broker
            .semaphore
            .acquire_many(UPSTREAM_CONCURRENCY as u32)
            .await
            .unwrap();
        let first = tokio::spawn({
            let broker = Arc::clone(&broker);
            async move { broker.call(request("q")).await }
        });
        while broker.inflight.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(BROKER_TIMEOUT - Duration::from_secs(1)).await;
        let later = tokio::spawn({
            let broker = Arc::clone(&broker);
            async move { broker.call(request("q")).await }
        });
        while broker
            .inflight
            .lock()
            .unwrap()
            .values()
            .next()
            .and_then(Shared::strong_count)
            != Some(4)
        {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(
            result_text(&first.await.unwrap()),
            result_text(&deadline_error())
        );
        drop(permits);
        assert_eq!(result_text(&later.await.unwrap()), "done");
    }

    #[tokio::test]
    async fn canceled_waiter_does_not_cancel_or_retain_the_producer() {
        let directory = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let sender_calls = Arc::clone(&calls);
        let context7 = Context7::with_sender(move |_, _| {
            let calls = Arc::clone(&sender_calls);
            async move {
                calls.fetch_add(1, AtomicOrdering::SeqCst);
                tokio::time::sleep(Duration::from_millis(25)).await;
                Ok(success("done"))
            }
        });
        let broker = broker(context7, 1, directory.path());
        let task_broker = Arc::clone(&broker);
        let task = tokio::spawn(async move { task_broker.call(request("q")).await });
        tokio::time::sleep(Duration::from_millis(5)).await;
        task.abort();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !broker.inflight.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("canceled waiter's producer must finish and clear its in-flight entry");
        assert!(broker.inflight.lock().unwrap().is_empty());
        broker.call(request("q")).await;
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 1);
    }

    #[test]
    fn pool_rotates_unknown_accounts_and_prefers_lower_usage() {
        let mut pool = Pool::default();
        pool.replace(records(3));
        let now = SystemTime::now();
        assert_eq!(pool.order(None, now), [0, 1, 2]);
        pool.advance();
        assert_eq!(pool.order(None, now), [1, 2, 0]);
        pool.accounts[0].quota = Some(Quota {
            limit: 100,
            remaining: 10,
            reset_at: now + Duration::from_secs(60),
            blocked: false,
        });
        pool.accounts[1].quota = Some(Quota {
            limit: 100,
            remaining: 80,
            reset_at: now + Duration::from_secs(60),
            blocked: false,
        });
        pool.accounts[2].quota = Some(Quota {
            limit: 100,
            remaining: 50,
            reset_at: now + Duration::from_secs(60),
            blocked: false,
        });
        assert_eq!(pool.order(None, now), [1, 2, 0]);
        pool.accounts[0].quota.as_mut().unwrap().reset_at = now - Duration::from_secs(1);
        assert_eq!(pool.accounts[0].usage(now), -1.0);
    }

    #[tokio::test]
    async fn queued_call_rechecks_cooldowns_after_the_semaphore() {
        let directory = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let sender_calls = Arc::clone(&calls);
        let context7 = Context7::with_sender(move |_, _| {
            let calls = Arc::clone(&sender_calls);
            async move {
                calls.fetch_add(1, AtomicOrdering::SeqCst);
                Ok(success("unexpected"))
            }
        });
        let broker = broker(context7, 2, directory.path());
        let permits = broker.semaphore.acquire_many(4).await.unwrap();
        let task_broker = Arc::clone(&broker);
        let task = tokio::spawn(async move { task_broker.call(request("queued")).await });
        loop {
            if broker.pool.lock().unwrap().next == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
        {
            let mut pool = broker.pool.lock().unwrap();
            for account in &mut pool.accounts {
                account.cooldown_until = Some(SystemTime::now() + Duration::from_secs(60));
            }
        }
        drop(permits);
        assert_eq!(task.await.unwrap().is_error, Some(true));
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 0);
    }

    #[tokio::test]
    async fn queued_call_shares_one_producer_after_keys_change() {
        let directory = tempfile::tempdir().unwrap();
        let upstream = Arc::new(Semaphore::new(0));
        let context7 = Context7::with_sender({
            let upstream = Arc::clone(&upstream);
            move |key, _| {
                let upstream = Arc::clone(&upstream);
                async move {
                    upstream.acquire().await.unwrap().forget();
                    Ok(success(&key))
                }
            }
        });
        let broker = broker(context7, 2, directory.path());
        let permits = broker
            .semaphore
            .acquire_many(UPSTREAM_CONCURRENCY as u32)
            .await
            .unwrap();
        let task_broker = Arc::clone(&broker);
        let task = tokio::spawn(async move { task_broker.call(request("queued")).await });
        tokio::time::timeout(Duration::from_secs(5), async {
            while broker.pool.lock().unwrap().next != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("tool call did not reach the queue");

        crate::config::remove_account(&broker.accounts_path, "account-0").unwrap();
        crate::config::remove_account(&broker.accounts_path, "account-1").unwrap();
        crate::config::add_account(&broker.accounts_path, "account-0", "ctx7sk-new").unwrap();
        let later = tokio::spawn({
            let broker = Arc::clone(&broker);
            async move { broker.call(request("queued")).await }
        });
        drop(permits);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let joined = {
                    let inflight = broker.inflight.lock().unwrap();
                    inflight.len() == 1
                        && inflight.values().next().and_then(Shared::strong_count) == Some(4)
                };
                if joined {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("calls did not join the same producer after key rotation");
        upstream.add_permits(1);
        assert_eq!(result_text(&task.await.unwrap()), "ctx7sk-new");
        assert_eq!(result_text(&later.await.unwrap()), "ctx7sk-new");
    }

    #[test]
    fn cache_persists_and_uses_one_mtime_ttl() {
        let directory = tempfile::tempdir().unwrap();
        let cache = directory.path().join("cache");
        let result = CallToolResult::success(vec![ContentBlock::text("cached")]);
        let key = Cache::request_hash(&request("q"));
        Cache::new(&cache, Duration::from_secs(60))
            .unwrap()
            .set_result(&key, "ctx7sk-key", &result)
            .unwrap();
        assert_eq!(
            Cache::new(&cache, Duration::from_secs(60))
                .unwrap()
                .result(&key, "ctx7sk-key")
                .unwrap()
                .content[0]
                .as_text()
                .unwrap()
                .text,
            "cached"
        );
        assert!(
            Cache::new(&cache, Duration::ZERO)
                .unwrap()
                .result(&key, "ctx7sk-key")
                .is_none()
        );
    }

    #[test]
    fn cache_cleanup_leaves_expired_unrelated_files_alone() {
        let directory = tempfile::tempdir().unwrap();
        let cache = directory.path().join("cache");
        ensure_private_directory(&cache).unwrap();
        let unrelated = cache.join("unrelated.json");
        let misleading = cache.join("result-not-ours.json");
        fs::write(&unrelated, "leave me").unwrap();
        fs::write(&misleading, "leave me too").unwrap();
        Cache::new(cache, Duration::ZERO).unwrap();
        assert_eq!(fs::read_to_string(unrelated).unwrap(), "leave me");
        assert_eq!(fs::read_to_string(misleading).unwrap(), "leave me too");
    }

    #[test]
    fn quota_retry_uses_the_earlier_deadline() {
        let next_day = retry_deadline(None, None);
        let quota = Quota {
            limit: 1,
            remaining: 0,
            reset_at: next_day + Duration::from_secs(1),
            blocked: true,
        };
        assert_eq!(retry_deadline(Some(&quota), None), next_day);
        let earlier = Quota {
            reset_at: next_day - Duration::from_secs(1),
            ..quota
        };
        assert_eq!(retry_deadline(Some(&earlier), None), earlier.reset_at);
        let retry_after = Duration::from_secs(5);
        let deadline = retry_deadline(Some(&quota), Some(retry_after));
        assert!(deadline <= SystemTime::now() + retry_after);
    }

    #[test]
    fn account_updates_do_not_restore_stale_quota_or_shorten_cooldowns() {
        let now = SystemTime::now();
        let mut account = Account::new(AccountRecord {
            name: "account".to_owned(),
            api_key: "ctx7sk-key".to_owned(),
        });
        account.update_quota(Some(Quota {
            limit: 100,
            remaining: 50,
            reset_at: now + Duration::from_secs(60),
            blocked: false,
        }));
        account.update_quota(Some(Quota {
            limit: 100,
            remaining: 60,
            reset_at: now + Duration::from_secs(60),
            blocked: false,
        }));
        assert_eq!(account.quota.as_ref().unwrap().remaining, 50);

        let later = now + Duration::from_secs(120);
        account.cool_until(later);
        account.cool_until(now + Duration::from_secs(30));
        assert_eq!(account.cooldown_until, Some(later));
    }
}
