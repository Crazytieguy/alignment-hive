//! Managed-mode supervision of the `CLIProxyAPI` child process.
//!
//! Ownership rules: the child port must be FREE
//! before spawning unless a persisted, identity-verified orphan from this
//! supervisor is still alive; readiness is an authenticated
//! application-level probe, never a bare TCP accept; the exact child PID,
//! start identity, executable, and process group are tracked and killed on
//! shutdown; restarts back off exponentially with a cap and reset after a
//! healthy stretch. Unknown or ambiguous listeners are never adopted or
//! killed.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::Context;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::sync::watch;

use crate::config::{
    Config, GeminiConfig, GptAuth, GptConfig, MuseMode, OpenAiProvider, ProviderModel,
    UpstreamConfig, derived_alias,
};
use crate::headers::GptUpstreamCredential;
use crate::state::{Dirs, create_private_dir, load_or_create_secret, write_private_atomic};

/// The managed child's loopback address, as the supervisor, the readiness
/// probe, and doctor all reach it.
#[must_use]
pub fn managed_base_url(port: u16) -> String {
    format!("http://{MANAGED_HOST}:{port}")
}

const MANAGED_HOST: &str = "127.0.0.1";

const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
const CHILD_IDENTITY_TIMEOUT: Duration = Duration::from_secs(1);
const REAPER_PORT_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Deserialize, Serialize)]
struct ChildRecord {
    format_version: u8,
    pid: i32,
    pgid: i32,
    executable: PathBuf,
    /// Platform-native process start identity: `/proc/<pid>/stat` clock ticks
    /// on Linux, and microseconds since the epoch on macOS. `None` marks the
    /// minimal record written immediately after spawn.
    start_time: Option<u64>,
}

#[derive(Debug, Eq, PartialEq)]
struct ProcessIdentity {
    executable: PathBuf,
    start_time: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ChildRecordStatus {
    Verified,
    Dead,
}

/// Timing knobs, overridable in tests.
#[derive(Clone, Debug)]
pub struct Tuning {
    pub readiness_timeout: Duration,
    pub readiness_poll: Duration,
    pub backoff_initial: Duration,
    pub backoff_max: Duration,
    /// Uptime after which the backoff resets (the child was genuinely healthy).
    pub backoff_reset_uptime: Duration,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            readiness_timeout: Duration::from_secs(20),
            readiness_poll: Duration::from_millis(250),
            backoff_initial: Duration::from_secs(1),
            backoff_max: Duration::from_secs(30),
            backoff_reset_uptime: Duration::from_mins(1),
        }
    }
}

/// What the request path needs from managed mode.
#[derive(Clone)]
pub struct ManagedHandle {
    pub base_url: String,
    pub credential: GptUpstreamCredential,
    ready: watch::Receiver<bool>,
}

impl ManagedHandle {
    #[must_use]
    pub fn is_ready(&self) -> bool {
        *self.ready.borrow()
    }

    /// A ready handle for a fake child at `base_url`, so tests can exercise
    /// what only managed mode does.
    #[cfg(test)]
    pub(crate) fn ready_for_tests(base_url: String) -> Self {
        Self {
            base_url,
            credential: GptUpstreamCredential::new("test-secret").unwrap(),
            ready: watch::channel(true).1,
        }
    }
}

/// Owns the supervision task. Dropping it ends the loop, which terminates
/// the child asynchronously; [`Supervisor::shutdown`] additionally waits
/// for that and escalates to `SIGKILL`, so the serve teardown calls it.
pub struct Supervisor {
    handle: ManagedHandle,
    shutdown_tx: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
    /// Live child's process group, shared with the supervision task so
    /// [`Supervisor::shutdown`] can force-kill it if the task does not stop
    /// in time (the pgid cannot be recycled while the child is unreaped).
    child_pgid: SharedPgid,
    child_record_file: PathBuf,
}

type SharedPgid = std::sync::Arc<std::sync::Mutex<Option<i32>>>;

/// Double-quoted YAML scalar encoding for EVERY string interpolated into the
/// generated config. Emits only `\"`, `\\`, and `\uXXXX` escapes — all valid
/// in YAML double-quoted style — and escapes DEL/C1 (which YAML's printable
/// set excludes and go-yaml refuses to scan) in addition to C0. Safety lives
/// here, not in per-field validation.
#[must_use]
pub fn yaml_quote(value: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{00}'..='\u{1f}' | '\u{7f}'..='\u{9f}' => {
                let _ = write!(out, "\\u{:04x}", character as u32);
            }
            _ => out.push(character),
        }
    }
    out.push('"');
    out
}

/// Where `[gpt] auth = "api-key"` sends GPT requests: the Codex executor
/// speaks the Responses API, which `api.openai.com` serves for API keys.
/// `CLIProxyAPI` drops a `codex-api-key` entry without a base URL.
const OPENAI_API_BASE: &str = "https://api.openai.com/v1";

/// The credentials the managed child gets from the router's config, beyond
/// the OAuth logins in its auth dir.
// No `Debug`: it carries API keys.
#[derive(Clone, Default)]
pub struct ChildCredentials {
    pub providers: Vec<OpenAiProvider>,
    pub gpt: GptConfig,
    /// Which Meta models the child serves, and which relay its Meta logins
    /// carry ([`crate::muse::sync_relay`]).
    pub muse: MuseMode,
    /// The Gemini family's switch and its AI Studio key.
    pub gemini: GeminiConfig,
    #[cfg(test)]
    pub(crate) test: TestOverrides,
}

/// What only a test changes about the child it runs.
#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct TestOverrides {
    /// A proxy for everything the child sends out (its config's `proxy-url`
    /// and its environment's), so the test sees where the child tries to
    /// connect and nothing gets there.
    pub(crate) proxy_url: Option<String>,
    /// Where the child sends its Gemini requests instead of Google, past
    /// the proxy above.
    pub(crate) gemini_base_url: Option<String>,
}

impl ChildCredentials {
    #[must_use]
    pub fn of(config: &Config) -> Self {
        Self {
            providers: config.openai_providers.clone(),
            gpt: config.gpt.clone(),
            muse: config.muse.mode(),
            gemini: config.gemini.clone(),
            #[cfg(test)]
            test: TestOverrides::default(),
        }
    }
}

/// The `payload:` entry that gives the `-ultrafast` twins their tier, which
/// the Claude translator would drop from the body: written into the final
/// Codex body of a request the router marked
/// ([`crate::service_tier::ULTRAFAST_RELAY_HEADER`]), before the routing hint
/// reads it. A request without the header, or for a model without the tier,
/// matches nothing.
fn ultrafast_payload_rule() -> String {
    use crate::service_tier::{ULTRAFAST, ULTRAFAST_RELAY_HEADER};
    use std::fmt::Write as _;
    let mut yaml = String::from("    - models:\n");
    let models = crate::config::ULTRAFAST_MODELS
        .into_iter()
        .chain(crate::config::RETIRED_TWIN_MODELS);
    for model in models {
        let _ = writeln!(yaml, "        - name: {}", yaml_quote(model));
        let _ = writeln!(yaml, "          protocol: {}", yaml_quote("codex"));
        yaml.push_str("          headers:\n");
        let _ = writeln!(
            yaml,
            "            {}: {}",
            yaml_quote(ULTRAFAST_RELAY_HEADER),
            yaml_quote(ULTRAFAST)
        );
    }
    yaml.push_str("      params:\n");
    let _ = writeln!(
        yaml,
        "        {}: {}",
        yaml_quote("service_tier"),
        yaml_quote(ULTRAFAST)
    );
    yaml
}

/// The `payload:` entries that write a turn's cyber access program
/// ([`crate::cyber_access`]), which the Claude translator has no field for,
/// into the final Codex body: one per program, each matching only a request
/// the router marked with that program
/// ([`crate::cyber_access::RELAY_HEADER`]).
fn cyber_access_payload_rules() -> String {
    use crate::cyber_access::{BODY_FIELD, CyberAccess, RELAY_HEADER};
    use std::fmt::Write as _;
    let mut yaml = String::new();
    for program in CyberAccess::ALL {
        yaml.push_str("    - models:\n");
        let _ = writeln!(yaml, "        - name: {}", yaml_quote("*"));
        let _ = writeln!(yaml, "          protocol: {}", yaml_quote("codex"));
        yaml.push_str("          headers:\n");
        let _ = writeln!(
            yaml,
            "            {}: {}",
            yaml_quote(RELAY_HEADER),
            yaml_quote(program.as_str())
        );
        yaml.push_str("      params:\n");
        let _ = writeln!(
            yaml,
            "        {}: {}",
            yaml_quote(BODY_FIELD),
            yaml_quote(program.as_str())
        );
    }
    yaml
}

/// Renders the `CLIProxyAPI` YAML config the router owns in managed mode.
/// Mirrors the config validated in live experiments: loopback bind, dedicated
/// auth dir, single local api key, cloak/control-panel/telemetry disabled.
/// Keyless providers are omitted (doctor and `verify-providers` flag them).
#[must_use]
pub fn upstream_config_yaml(
    port: u16,
    auth_dir: &std::path::Path,
    secret: &str,
    credentials: &ChildCredentials,
) -> String {
    use std::fmt::Write as _;
    let providers = &credentials.providers;
    let mut yaml = format!(
        r"# Generated by model-router; edits are overwritten on every managed start.
host: {host}
port: {port}

auth-dir: {auth_dir}

api-keys:
  - {secret}

remote-management:
  allow-remote: false
  secret-key: {empty}
  disable-control-panel: true

debug: false
logging-to-file: false
usage-statistics-enabled: false

disable-claude-cloak-mode: true

# One login per provider leaves a cooldown nothing to fail over to: it only
# refuses requests locally. A Codex usage limit cooled the login until its
# `resets_at`, so a raised limit stayed refused until a restart.
disable-cooling: true

routing:
  strategy: {strategy}
  session-affinity: false
",
        host = yaml_quote(MANAGED_HOST),
        auth_dir = yaml_quote(&auth_dir.display().to_string()),
        secret = yaml_quote(secret),
        empty = yaml_quote(""),
        strategy = yaml_quote("round-robin"),
    );
    #[cfg(test)]
    if let Some(proxy_url) = &credentials.test.proxy_url {
        let _ = writeln!(yaml, "\nproxy-url: {}", yaml_quote(proxy_url));
    }
    // One `oauth-excluded-models` mapping holds every exclusion: a second
    // key would replace the first. Why each is there, and the logins that
    // can undo one: model-router's exclusions module.
    let exclusions = crate::exclusions::required(credentials.muse, credentials.gpt.auth);
    if !exclusions.is_empty() {
        yaml.push_str("\noauth-excluded-models:\n");
    }
    for exclusion in &exclusions {
        let _ = writeln!(
            yaml,
            "  {}:\n    - {}",
            exclusion.provider.key,
            yaml_quote(exclusion.pattern)
        );
    }
    if credentials.gpt.auth == GptAuth::ApiKey {
        // The Codex executor otherwise adds an image_generation tool, which
        // OpenAI rejects for API orgs without image generation enabled.
        yaml.push_str("\ndisable-image-generation: true\n");
        if let Some(api_key) = &credentials.gpt.api_key {
            yaml.push_str("\ncodex-api-key:\n");
            let _ = writeln!(yaml, "  - api-key: {}", yaml_quote(api_key));
            let _ = writeln!(yaml, "    base-url: {}", yaml_quote(OPENAI_API_BASE));
            // The router's GPT web searches ask `/v1/alpha/search`, which
            // the API serves too, but CLIProxyAPI only routes it to a key
            // that opts in.
            yaml.push_str("    alpha-search: true\n");
        }
    }
    yaml.push_str(&gemini_key_section(credentials));
    // A model that asked for sub-provider pinning and has none is left out
    // (fail closed: model-not-found beats running unpinned), and a provider
    // with nothing left is left out whole — an empty `models:` list is a
    // shape CLIProxyAPI has never been shown to accept.
    let served: Vec<(&OpenAiProvider, &str, Vec<&ProviderModel>)> = providers
        .iter()
        .filter_map(|provider| {
            let api_key = provider.api_key.as_deref()?;
            let models: Vec<_> = provider
                .models
                .iter()
                .filter(|model| model.is_served())
                .collect();
            (!models.is_empty()).then_some((provider, api_key, models))
        })
        .collect();
    if !served.is_empty() {
        yaml.push_str("\nopenai-compatibility:\n");
        for (provider, api_key, models) in &served {
            let _ = writeln!(yaml, "  - name: {}", yaml_quote(&provider.name));
            let _ = writeln!(yaml, "    base-url: {}", yaml_quote(&provider.base_url));
            yaml.push_str("    api-key-entries:\n");
            let _ = writeln!(yaml, "      - api-key: {}", yaml_quote(api_key));
            yaml.push_str("    models:\n");
            for model in models {
                let _ = writeln!(yaml, "      - name: {}", yaml_quote(&model.name));
                let alias = derived_alias(&model.routing_id);
                let _ = writeln!(yaml, "        alias: {}", yaml_quote(&alias));
            }
        }
    }
    // Sub-provider pins ride CLIProxyAPI's payload rules: one rule per
    // pinned model, scoped by the model's alias (unique per route, unlike
    // the upstream name), setting OpenRouter's `provider.only`. Measured to
    // reach OpenRouter.
    let pinned: Vec<(&ProviderModel, &Vec<String>)> = served
        .iter()
        .flat_map(|(_, _, models)| models.iter().copied())
        .filter_map(|model| Some((model, model.pinned_providers.as_ref()?)))
        .collect();
    yaml.push_str(&payload_section(&pinned));
    yaml
}

/// The `gemini-api-key:` section: the AI Studio key with exactly the
/// built-in Gemini models declared under it
/// ([`crate::config::GEMINI_MODELS`] says why), each with the levels the
/// child clamps an effort to. Nothing while `[gemini]` is off or has no key:
/// the routes then fail, and doctor says why. No `base-url`: the child's
/// default is Google's API.
fn gemini_key_section(credentials: &ChildCredentials) -> String {
    use std::fmt::Write as _;
    let gemini = &credentials.gemini;
    let Some(api_key) = gemini.api_key.as_deref().filter(|_| gemini.enabled) else {
        return String::new();
    };
    let mut yaml = String::from("\ngemini-api-key:\n");
    let _ = writeln!(yaml, "  - api-key: {}", yaml_quote(api_key));
    #[cfg(test)]
    if let Some(base_url) = &credentials.test.gemini_base_url {
        let _ = writeln!(yaml, "    base-url: {}", yaml_quote(base_url));
        let _ = writeln!(yaml, "    proxy-url: {}", yaml_quote("direct"));
    }
    yaml.push_str("    models:\n");
    for (model, _) in crate::config::GEMINI_MODELS {
        let _ = writeln!(yaml, "      - name: {}", yaml_quote(model));
        let _ = writeln!(yaml, "        alias: {}", yaml_quote(model));
        yaml.push_str("        thinking:\n          levels:\n");
        for level in crate::config::gemini_thinking_levels(model) {
            let _ = writeln!(yaml, "            - {}", yaml_quote(level));
        }
    }
    yaml
}

/// The `payload:` section: the `-ultrafast` twins' rule and the cyber
/// access rules, which match only a request the router marked, the filters
/// that keep Claude Code's `max_tokens` off every non-Claude provider, and
/// one rule per pinned model.
fn payload_section(pinned: &[(&ProviderModel, &Vec<String>)]) -> String {
    use std::fmt::Write as _;
    let mut yaml = String::from("\npayload:\n  override:\n");
    yaml.push_str(&ultrafast_payload_rule());
    yaml.push_str(&cyber_access_payload_rules());
    // Since 8.0.53 the child forwards a Claude request's `max_tokens` to
    // Codex, xAI and Meta as `max_output_tokens`, where reasoning counts
    // against it: Claude Code's 32000 would cut long high-effort GPT turns
    // short. Up to 8.0.52 no cap reached them; this keeps it that way.
    // `codex` is the target format of the Codex and xAI executors, `meta`
    // Meta's. Since 8.1.3 the Gemini translator does the same with
    // `generationConfig.maxOutputTokens`, where thinking counts too; up to
    // 8.1.2 Google's default applied. The executor clamps it to the model's
    // limit before these rules run, so the filter still removes it. The
    // real-child test holds each pin to no cap reaching Google.
    yaml.push_str("  filter:\n");
    let rules: [(&[&str], &str); 2] = [
        (&["codex", "meta"], "max_output_tokens"),
        (&["gemini"], "generationConfig.maxOutputTokens"),
    ];
    for (protocols, param) in rules {
        yaml.push_str("    - models:\n");
        for protocol in protocols {
            let _ = writeln!(yaml, "        - name: {}", yaml_quote("*"));
            let _ = writeln!(yaml, "          protocol: {}", yaml_quote(protocol));
            let _ = writeln!(yaml, "          from-protocol: {}", yaml_quote("claude"));
        }
        let _ = writeln!(yaml, "      params:\n        - {}", yaml_quote(param));
    }
    if !pinned.is_empty() {
        yaml.push_str("  override-raw:\n");
        for (model, providers) in pinned {
            let alias = derived_alias(&model.routing_id);
            let preference = serde_json::json!({ "only": providers }).to_string();
            let _ = writeln!(yaml, "    - models:");
            let _ = writeln!(yaml, "        - name: {}", yaml_quote(&alias));
            let _ = writeln!(yaml, "          protocol: {}", yaml_quote("openai"));
            let _ = writeln!(yaml, "      params:");
            let _ = writeln!(
                yaml,
                "        {}: {}",
                yaml_quote("provider"),
                yaml_quote(&preference)
            );
        }
    }
    yaml
}

/// Prepares managed-mode state on disk and returns the paths involved.
/// Idempotent; shared by `serve` (before every spawn, so the child loads
/// each Meta login with its relay already in line) and `login`.
///
/// # Errors
/// Returns an error when directories, the secret, or the config cannot be
/// created. A Meta login that cannot be brought in line is logged instead:
/// the Muse gate refuses Muse requests until it is, and GPT and Grok
/// traffic should not wait on it.
pub fn prepare_managed_state(
    dirs: &Dirs,
    upstream: &UpstreamConfig,
    credentials: &ChildCredentials,
) -> anyhow::Result<ManagedPaths> {
    let secret = load_or_create_secret(dirs)?;
    create_private_dir(&dirs.auth_dir())?;
    create_private_dir(&dirs.log_dir())?;
    sync_muse_relay(&dirs.auth_dir(), credentials.muse);
    let exclusions = crate::exclusions::required(credentials.muse, credentials.gpt.auth);
    let logins = crate::logins::walk(&dirs.auth_dir());
    if let Some(reason) = crate::exclusions::overridden(&logins, &exclusions) {
        tracing::error!("{reason}");
    }
    let yaml = upstream_config_yaml(upstream.port, &dirs.auth_dir(), &secret, credentials);
    write_private_atomic(&dirs.upstream_config_file(), yaml.as_bytes())?;
    Ok(ManagedPaths {
        upstream_config: dirs.upstream_config_file(),
        auth_dir: dirs.auth_dir(),
        log_file: child_log_path(dirs),
        #[cfg(test)]
        test_proxy_url: credentials.test.proxy_url.clone(),
    })
}

/// The managed `CLIProxyAPI` child's log file.
#[must_use]
pub fn child_log_path(dirs: &Dirs) -> PathBuf {
    dirs.log_dir().join("cliproxyapi.log")
}

/// [`crate::muse::sync_relay`], logged.
fn sync_muse_relay(auth_dir: &Path, mode: MuseMode) {
    match crate::muse::sync_relay(auth_dir, mode) {
        Ok(rewritten) if rewritten.is_empty() => {}
        Ok(rewritten) => tracing::info!(
            logins = ?rewritten,
            mode = mode.as_str(),
            "brought the Meta logins' Contributor header relay in line with the Muse mode"
        ),
        Err(error) => tracing::error!(
            %error,
            mode = mode.as_str(),
            "could not bring the Meta logins in line with the Muse mode; Muse requests are \
             refused until they are"
        ),
    }
}

pub struct ManagedPaths {
    pub upstream_config: PathBuf,
    pub auth_dir: PathBuf,
    pub log_file: PathBuf,
    #[cfg(test)]
    pub(crate) test_proxy_url: Option<String>,
}

impl Supervisor {
    /// Starts the supervision loop. Only cheap local state (secret,
    /// directories) is prepared up front; acquisition, the port-free check,
    /// spawning, and readiness all run — and retry with backoff — INSIDE the
    /// loop, so a failing cliproxy upstream never takes down the Claude gateway.
    ///
    /// # Errors
    /// Returns an error only when local state (directories, the create-once
    /// secret) cannot be prepared.
    pub fn start(
        dirs: &Dirs,
        upstream: &UpstreamConfig,
        credentials: ChildCredentials,
        tuning: Tuning,
    ) -> anyhow::Result<Self> {
        let secret = load_or_create_secret(dirs)?;
        let credential = GptUpstreamCredential::new(&secret)
            .context("generated secret is not a valid header value")?
            .for_muse_mode(credentials.muse);
        let base_url = managed_base_url(upstream.port);
        let (ready_tx, ready_rx) = watch::channel(false);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let handle = ManagedHandle {
            base_url: base_url.clone(),
            credential: credential.clone(),
            ready: ready_rx,
        };
        let child_pgid: SharedPgid = std::sync::Arc::new(std::sync::Mutex::new(None));
        let task = tokio::spawn(supervise(
            dirs.clone(),
            upstream.clone(),
            credentials,
            base_url,
            credential,
            ready_tx,
            shutdown_rx,
            tuning,
            child_pgid.clone(),
        ));
        Ok(Self {
            handle,
            shutdown_tx,
            task,
            child_pgid,
            child_record_file: dirs.upstream_child_file(),
        })
    }

    #[must_use]
    pub fn handle(&self) -> ManagedHandle {
        self.handle.clone()
    }

    /// Stops the supervision loop and terminates the child process group.
    /// Never returns with the child possibly alive: if the task does not
    /// stop within the `SIGTERM` grace plus slack, the tracked group is
    /// `SIGKILL`ed directly.
    pub async fn shutdown(mut self) {
        let _ = self.shutdown_tx.send(true);
        // Child SIGTERM grace plus slack, keeping this below the
        // service-manager budget.
        let deadline = SHUTDOWN_GRACE + Duration::from_secs(2);
        if tokio::time::timeout(deadline, &mut self.task)
            .await
            .is_err()
        {
            tracing::warn!("supervision task did not stop in time; aborting it");
            // Abort so a detached task can never spawn a child later; there
            // is no await between spawn and pgid tracking, so aborting cannot
            // interleave past a spawn without the slot being set.
            self.task.abort();
            let _ = self.task.await;
            if let Some(pgid) = self
                .child_pgid
                .lock()
                .map_or(None, |slot| *slot)
                .filter(|pgid| *pgid > 0)
            {
                tracing::warn!("force-killing child group");
                let _ = signal_group(pgid, libc::SIGKILL);
                clear_child_record_path(&self.child_record_file);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn supervise(
    dirs: Dirs,
    upstream: UpstreamConfig,
    credentials: ChildCredentials,
    base_url: String,
    credential: GptUpstreamCredential,
    ready_tx: watch::Sender<bool>,
    mut shutdown_rx: watch::Receiver<bool>,
    tuning: Tuning,
    child_pgid: SharedPgid,
) {
    let probe_client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(5))
        .build()
        .expect("probe client always builds");
    let mut backoff = tuning.backoff_initial;
    loop {
        if is_shutdown(&shutdown_rx) {
            return;
        }
        // Every fallible startup step retries here instead of failing the
        // router: acquisition (network), state prep (disk), the port-free
        // check (stale process), spawning, and readiness.
        let attempt = attempt_child(
            &dirs,
            &upstream,
            &credentials,
            &base_url,
            &credential,
            &probe_client,
            &ready_tx,
            &mut shutdown_rx,
            &tuning,
            &child_pgid,
        )
        .await;
        let started_at = match attempt {
            ChildAttempt::Shutdown => return,
            ChildAttempt::Failed => None,
            ChildAttempt::Ran { started_at } => Some(started_at),
        };

        if started_at.is_some_and(|started_at| started_at.elapsed() >= tuning.backoff_reset_uptime)
        {
            backoff = tuning.backoff_initial;
        }
        if wait_or_shutdown(&mut shutdown_rx, backoff).await {
            return;
        }
        backoff = (backoff * 2).min(tuning.backoff_max);
    }
}

enum ChildAttempt {
    /// Shutdown was requested; the loop must exit.
    Shutdown,
    /// Setup failed before a child ran; back off and retry.
    Failed,
    /// A child ran (ready or not) and exited or was terminated.
    Ran { started_at: std::time::Instant },
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
async fn attempt_child(
    dirs: &Dirs,
    upstream: &UpstreamConfig,
    credentials: &ChildCredentials,
    base_url: &str,
    credential: &GptUpstreamCredential,
    probe_client: &reqwest::Client,
    ready_tx: &watch::Sender<bool>,
    shutdown_rx: &mut watch::Receiver<bool>,
    tuning: &Tuning,
    child_pgid: &SharedPgid,
) -> ChildAttempt {
    // Acquisition can block on a slow first-run download; stay
    // cancellation-aware so shutdown never waits behind it.
    let binary = tokio::select! {
        acquired = crate::acquire::ensure_upstream(dirs) => match acquired {
            Ok(binary) => binary,
            Err(error) => {
                tracing::error!(%error, "failed to acquire cli-proxy-api; will retry");
                return ChildAttempt::Failed;
            }
        },
        _ = shutdown_rx.changed() => return ChildAttempt::Shutdown,
    };
    let paths = match prepare_managed_state(dirs, upstream, credentials) {
        Ok(paths) => paths,
        Err(error) => {
            tracing::error!(%error, "failed to prepare managed state; will retry");
            return ChildAttempt::Failed;
        }
    };
    // The port must be free before every spawn: a foreign listener here
    // would receive prompts and the injected secret. The only exception is a
    // process group whose persisted identity still matches in every field.
    if port_in_use(upstream.port).await && !reap_recorded_child(dirs, upstream.port).await {
        tracing::error!(
            port = upstream.port,
            "port is already in use; refusing to adopt an unknown listener as the cliproxy \
             upstream. If a stale cli-proxy-api is running, stop it, or change \
             [upstreams.cliproxy] port in the config. Will retry."
        );
        return ChildAttempt::Failed;
    }

    // Never spawn after shutdown was requested: the port check and the
    // reaper above are plain awaits, so this re-check is load-bearing.
    if is_shutdown(shutdown_rx) {
        return ChildAttempt::Shutdown;
    }

    let started_at = std::time::Instant::now();
    let mut child = match spawn_child(&binary, &paths).await {
        Ok(child) => child,
        Err(error) => {
            tracing::error!(%error, "failed to spawn cli-proxy-api");
            return ChildAttempt::Failed;
        }
    };
    let pgid = child.id().map(|id| i32::try_from(id).unwrap_or(0));
    let mut record = match persist_minimal_spawned_child(dirs, &binary, &child, pgid) {
        Ok(record) => record,
        Err(error) => {
            tracing::error!(%error, "failed to persist cli-proxy-api child identity");
            discard_unpersistable_child(dirs, child_pgid, &mut child, pgid).await;
            return ChildAttempt::Failed;
        }
    };
    set_pgid(child_pgid, pgid);
    if let Err(error) = enrich_spawned_child_record(dirs, &mut child, &mut record).await {
        tracing::error!(%error, "failed to persist cli-proxy-api child identity");
        discard_unpersistable_child(dirs, child_pgid, &mut child, pgid).await;
        return ChildAttempt::Failed;
    }
    tracing::info!(pid = ?child.id(), "cli-proxy-api started");

    // Readiness: authenticated /v1/models probe against our own child. The
    // probe itself is cancellation-aware — shutdown never waits behind a
    // blackholed probe.
    let ready_deadline = std::time::Instant::now() + tuning.readiness_timeout;
    let mut became_ready = false;
    let mut exited_during_startup = false;
    while std::time::Instant::now() < ready_deadline {
        if is_shutdown(shutdown_rx) {
            terminate(&mut child, pgid).await;
            clear_child_tracking(dirs, child_pgid);
            return ChildAttempt::Shutdown;
        }
        if let Ok(Some(status)) = child.try_wait() {
            tracing::error!(%status, "cli-proxy-api exited during startup");
            clear_child_tracking(dirs, child_pgid);
            exited_during_startup = true;
            break;
        }
        tokio::select! {
            ready = probe_ready(probe_client, base_url, credential) => {
                if ready {
                    became_ready = true;
                    break;
                }
            }
            _ = shutdown_rx.changed() => {
                terminate(&mut child, pgid).await;
                clear_child_tracking(dirs, child_pgid);
                return ChildAttempt::Shutdown;
            }
        }
        if wait_or_shutdown(shutdown_rx, tuning.readiness_poll).await {
            terminate(&mut child, pgid).await;
            clear_child_tracking(dirs, child_pgid);
            return ChildAttempt::Shutdown;
        }
    }
    if exited_during_startup {
        return ChildAttempt::Ran { started_at };
    }
    if became_ready {
        tracing::info!("cliproxy upstream ready");
        let _ = ready_tx.send(true);
    } else {
        // A live child that never becomes ready is a hang, not a crash:
        // terminate it and let the backoff loop start a fresh one, or GPT
        // routing would stay degraded forever.
        tracing::error!(
            log = %paths.log_file.display(),
            "cli-proxy-api did not become ready in time; restarting it (see its log)"
        );
        terminate(&mut child, pgid).await;
        clear_child_tracking(dirs, child_pgid);
        return ChildAttempt::Ran { started_at };
    }

    // Wait for exit or shutdown.
    let attempt = tokio::select! {
        status = child.wait() => {
            let _ = ready_tx.send(false);
            match status {
                Ok(status) => tracing::error!(%status, "cli-proxy-api exited; restarting"),
                Err(error) => tracing::error!(%error, "failed to wait on cli-proxy-api"),
            }
            ChildAttempt::Ran { started_at }
        }
        _ = shutdown_rx.changed() => {
            let _ = ready_tx.send(false);
            terminate(&mut child, pgid).await;
            ChildAttempt::Shutdown
        }
    };
    clear_child_tracking(dirs, child_pgid);
    attempt
}

fn persist_minimal_spawned_child(
    dirs: &Dirs,
    binary: &Path,
    child: &tokio::process::Child,
    pgid: Option<i32>,
) -> anyhow::Result<ChildRecord> {
    let record = minimal_child_record(dirs, binary, child, pgid)?;
    write_child_record(dirs, &record)?;
    Ok(record)
}

async fn enrich_spawned_child_record(
    dirs: &Dirs,
    child: &mut tokio::process::Child,
    record: &mut ChildRecord,
) -> anyhow::Result<()> {
    let deadline = std::time::Instant::now() + CHILD_IDENTITY_TIMEOUT;
    let identity = loop {
        if child.try_wait()?.is_some() {
            anyhow::bail!("cli-proxy-api exited before its identity could be persisted");
        }
        if let Ok(identity) = process_identity(record.pid)
            && identity.executable == record.executable
            && process_group(record.pid).is_ok_and(|live_pgid| live_pgid == record.pgid)
        {
            break identity;
        }
        if std::time::Instant::now() >= deadline {
            anyhow::bail!("cli-proxy-api identity did not become verifiable after spawn");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    record.start_time = Some(identity.start_time);
    write_child_record(dirs, record)
}

fn minimal_child_record(
    dirs: &Dirs,
    binary: &Path,
    child: &tokio::process::Child,
    pgid: Option<i32>,
) -> anyhow::Result<ChildRecord> {
    let child_pid = child
        .id()
        .and_then(|pid| i32::try_from(pid).ok())
        .filter(|pid| *pid > 0)
        .context("spawned child has no valid PID")?;
    let pgid = pgid
        .filter(|pgid| *pgid == child_pid)
        .context("spawned child is not the leader of the process group model-router created")?;
    Ok(ChildRecord {
        format_version: 1,
        pid: child_pid,
        pgid,
        executable: canonical_cached_executable(&dirs.cache_dir, binary)?,
        start_time: None,
    })
}

fn write_child_record(dirs: &Dirs, record: &ChildRecord) -> anyhow::Result<()> {
    let encoded = serde_json::to_vec_pretty(record).context("failed to encode child identity")?;
    write_private_atomic(&dirs.upstream_child_file(), &encoded)
        .context("failed to write child identity")
}

fn canonical_cached_executable(cache_dir: &Path, executable: &Path) -> anyhow::Result<PathBuf> {
    let executable = fs::canonicalize(executable).with_context(|| {
        format!(
            "failed to resolve cli-proxy-api executable {}",
            executable.display()
        )
    })?;
    let cache_dir = fs::canonicalize(cache_dir)
        .with_context(|| format!("failed to resolve cache dir {}", cache_dir.display()))?;
    anyhow::ensure!(
        executable.starts_with(&cache_dir),
        "cli-proxy-api executable {} is outside model-router cache dir {}",
        executable.display(),
        cache_dir.display()
    );
    Ok(executable)
}

/// Reaps only a process whose PID, process group, executable, and recorded
/// start time all still match a private record written after spawn. A minimal
/// record safely omits only the start-time check. Any ambiguity leaves the
/// listener untouched and preserves the existing refusal path.
async fn reap_recorded_child(dirs: &Dirs, port: u16) -> bool {
    let record = match load_child_record(dirs) {
        Ok(Some(record)) => record,
        Ok(None) => return false,
        Err(error) => {
            tracing::warn!(
                %error,
                "cannot verify recorded cli-proxy-api child; keeping child identity record"
            );
            return false;
        }
    };
    match verify_child_record(dirs, &record) {
        Ok(ChildRecordStatus::Verified) => {}
        Ok(ChildRecordStatus::Dead) => {
            tracing::warn!(
                pid = record.pid,
                "recorded cli-proxy-api PID is dead; clearing child identity record"
            );
            clear_child_record(dirs);
            return false;
        }
        Err(error) => {
            tracing::warn!(
                %error,
                pid = record.pid,
                "recorded child identity does not verify; keeping child identity record"
            );
            return false;
        }
    }

    tracing::warn!(
        pid = record.pid,
        pgid = record.pgid,
        port,
        "reaping identity-verified stale cli-proxy-api process group"
    );
    // SIGKILL avoids a later signal after the group leader exits, when the
    // identity could no longer be checked against PID reuse.
    if let Err(error) = signal_group(record.pgid, libc::SIGKILL) {
        tracing::warn!(
            %error,
            "failed to kill verified stale cli-proxy-api process group"
        );
        return false;
    }
    clear_child_record(dirs);

    let deadline = std::time::Instant::now() + REAPER_PORT_TIMEOUT;
    while port_in_use(port).await {
        if std::time::Instant::now() >= deadline {
            tracing::warn!(port, "port remained occupied after stale-child reaping");
            return false;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    true
}

fn load_child_record(dirs: &Dirs) -> anyhow::Result<Option<ChildRecord>> {
    let path = dirs.upstream_child_file();
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", path.display()));
        }
    };
    serde_json::from_slice(&bytes)
        .with_context(|| format!("failed to parse {}", path.display()))
        .map(Some)
}

fn verify_child_record(dirs: &Dirs, record: &ChildRecord) -> anyhow::Result<ChildRecordStatus> {
    anyhow::ensure!(record.format_version == 1, "unknown child record format");
    anyhow::ensure!(record.pid > 0, "recorded PID is invalid");
    anyhow::ensure!(
        record.pgid == record.pid,
        "recorded process group is invalid"
    );
    if !process_is_live(record.pid).context("failed to check recorded PID liveness")? {
        return Ok(ChildRecordStatus::Dead);
    }
    let executable = canonical_cached_executable(&dirs.cache_dir, &record.executable)?;
    anyhow::ensure!(
        executable == record.executable,
        "recorded executable is not a resolved path under the model-router cache"
    );
    let identity = process_identity(record.pid).context("recorded PID is not inspectable")?;
    anyhow::ensure!(
        identity.executable == record.executable,
        "live executable does not match the record"
    );
    if let Some(start_time) = record.start_time {
        anyhow::ensure!(
            identity.start_time == start_time,
            "live process start time does not match the record"
        );
    }
    anyhow::ensure!(
        process_group(record.pid).is_ok_and(|pgid| pgid == record.pgid),
        "live process group does not match the record"
    );
    Ok(ChildRecordStatus::Verified)
}

fn clear_child_record(dirs: &Dirs) {
    clear_child_record_path(&dirs.upstream_child_file());
}

async fn discard_unpersistable_child(
    dirs: &Dirs,
    child_pgid: &SharedPgid,
    child: &mut tokio::process::Child,
    pgid: Option<i32>,
) {
    // A persistence failure may mean no usable record exists; kill the child
    // rather than risk leaving an unadoptable orphan.
    terminate(child, pgid).await;
    clear_child_tracking(dirs, child_pgid);
}

fn clear_child_tracking(dirs: &Dirs, child_pgid: &SharedPgid) {
    clear_child_record(dirs);
    set_pgid(child_pgid, None);
}

fn clear_child_record_path(path: &Path) {
    if let Err(error) = fs::remove_file(path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(%error, path = %path.display(), "failed to clear child identity record");
    }
}

fn process_is_live(pid: i32) -> std::io::Result<bool> {
    // SAFETY: signal 0 only checks whether the supplied PID exists and is
    // signalable; it does not deliver a signal.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ESRCH) => Ok(false),
        Some(libc::EPERM) => Ok(true),
        _ => Err(error),
    }
}

fn process_group(pid: i32) -> std::io::Result<i32> {
    // SAFETY: `getpgid` only inspects the supplied PID.
    let live_group = unsafe { libc::getpgid(pid) };
    if live_group < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(live_group)
    }
}

/// Signals a process group model-router created. The only `killpg` site.
fn signal_group(pgid: i32, signal: i32) -> std::io::Result<()> {
    // SAFETY: every caller signals a group this supervisor spawned and has
    // verified (or still holds unreaped, so the pgid cannot be recycled).
    if unsafe { libc::killpg(pgid, signal) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
fn process_identity(pid: i32) -> std::io::Result<ProcessIdentity> {
    let executable = fs::read_link(format!("/proc/{pid}/exe"))?;
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    // The parenthesized comm field may itself contain spaces or `)`, so split
    // after its final closing parenthesis. The remainder starts at field 3;
    // process start time is field 22, hence index 19.
    let fields = stat
        .rsplit_once(") ")
        .map(|(_, fields)| fields)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid proc stat"))?;
    let start_time = fields
        .split_whitespace()
        .nth(19)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "missing start time"))?
        .parse()
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    Ok(ProcessIdentity {
        executable,
        start_time,
    })
}

#[cfg(target_os = "macos")]
fn process_identity(pid: i32) -> std::io::Result<ProcessIdentity> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    // SAFETY: both calls receive correctly sized, writable buffers; successful
    // byte counts are checked before any fields or path bytes are read.
    unsafe {
        let mut info = std::mem::zeroed::<libc::proc_bsdinfo>();
        let info_size = i32::try_from(std::mem::size_of::<libc::proc_bsdinfo>())
            .expect("proc_bsdinfo size fits i32");
        let read = libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            std::ptr::addr_of_mut!(info).cast(),
            info_size,
        );
        if read != info_size {
            return Err(std::io::Error::last_os_error());
        }
        let mut path = vec![0_u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        let path_len = libc::proc_pidpath(
            pid,
            path.as_mut_ptr().cast(),
            u32::try_from(path.len()).expect("process path buffer fits u32"),
        );
        if path_len <= 0 {
            return Err(std::io::Error::last_os_error());
        }
        path.truncate(usize::try_from(path_len).expect("positive path length fits usize"));
        let start_time = info
            .pbi_start_tvsec
            .checked_mul(1_000_000)
            .and_then(|seconds| seconds.checked_add(info.pbi_start_tvusec))
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "start time overflow")
            })?;
        Ok(ProcessIdentity {
            executable: PathBuf::from(OsStr::from_bytes(&path)),
            start_time,
        })
    }
}

fn set_pgid(slot: &SharedPgid, pgid: impl Into<Option<i32>>) {
    if let Ok(mut guard) = slot.lock() {
        *guard = pgid.into();
    }
}

/// True when shutdown was requested — or the `Supervisor` was dropped
/// (sender gone), which must also stop the loop or it would spin hot.
fn is_shutdown(shutdown_rx: &watch::Receiver<bool>) -> bool {
    shutdown_rx.has_changed().is_err() || *shutdown_rx.borrow()
}

/// Returns true when shutdown was requested during the wait.
async fn wait_or_shutdown(shutdown_rx: &mut watch::Receiver<bool>, wait: Duration) -> bool {
    tokio::select! {
        () = tokio::time::sleep(wait) => is_shutdown(shutdown_rx),
        _ = shutdown_rx.changed() => is_shutdown(shutdown_rx),
    }
}

async fn spawn_child(
    binary: &PathBuf,
    paths: &ManagedPaths,
) -> anyhow::Result<tokio::process::Child> {
    let log = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&paths.log_file)
        .await
        .with_context(|| format!("failed to open {}", paths.log_file.display()))?;
    let mut log_for_stamp = log.try_clone().await?;
    let stamp = format!(
        "\n--- model-router spawning cli-proxy-api at {} ---\n",
        chrono::Utc::now().to_rfc3339()
    );
    let _ = log_for_stamp.write_all(stamp.as_bytes()).await;
    let log_std = log.into_std().await;
    let stderr_log = log_std.try_clone().context("failed to clone log handle")?;

    let mut command = tokio::process::Command::new(binary);
    command
        .arg("-config")
        .arg(&paths.upstream_config)
        .stdin(Stdio::null())
        .stdout(log_std)
        .stderr(stderr_log);
    #[cfg(test)]
    if let Some(proxy_url) = &paths.test_proxy_url {
        for name in ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"] {
            command.env(name, proxy_url);
        }
    }
    // A test that panics drops its supervisor without shutting it down; the
    // real child would otherwise outlive the test and its temp dir.
    #[cfg(test)]
    command.kill_on_drop(true);
    // New process group so shutdown can kill the child and anything it
    // spawns without touching the router's own group.
    command.process_group(0);
    command.spawn().context("failed to spawn cli-proxy-api")
}

async fn terminate(child: &mut tokio::process::Child, pgid: Option<i32>) {
    if let Some(pgid) = pgid.filter(|pgid| *pgid > 0) {
        let _ = signal_group(pgid, libc::SIGTERM);
        if matches!(
            tokio::time::timeout(SHUTDOWN_GRACE, child.wait()).await,
            Ok(Ok(_))
        ) {
            return;
        }
        tracing::warn!("cli-proxy-api ignored SIGTERM; killing");
        let _ = signal_group(pgid, libc::SIGKILL);
        let _ = child.wait().await;
        return;
    }
    let _ = child.kill().await;
}

/// Authenticated readiness probe: /v1/models with the injected credential
/// must return 200 JSON. A bare TCP accept is never treated as readiness.
/// Uses the same `GptUpstreamCredential` as the proxy request path so the
/// probe can never validate a different auth shape than real requests use.
async fn probe_ready(
    client: &reqwest::Client,
    base_url: &str,
    credential: &GptUpstreamCredential,
) -> bool {
    let Ok(response) = credential
        .apply(client.get(format!("{base_url}/v1/models")))
        .send()
        .await
    else {
        return false;
    };
    if !response.status().is_success() {
        return false;
    }
    let Ok(body) = response.bytes().await else {
        return false;
    };
    serde_json::from_slice::<serde_json::Value>(&body).is_ok_and(|value| value.is_object())
}

/// True when something is already listening on the loopback port.
async fn port_in_use(port: u16) -> bool {
    tokio::net::TcpStream::connect((MANAGED_HOST, port))
        .await
        .is_ok()
}

#[cfg(test)]
mod real_child_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn with_providers(providers: Vec<OpenAiProvider>) -> ChildCredentials {
        ChildCredentials {
            providers,
            ..ChildCredentials::default()
        }
    }

    fn with_gpt(auth: GptAuth, api_key: Option<&str>) -> ChildCredentials {
        ChildCredentials {
            gpt: GptConfig {
                auth,
                api_key: api_key.map(str::to_string),
                ..GptConfig::default()
            },
            ..ChildCredentials::default()
        }
    }

    #[test]
    fn subscription_auth_adds_nothing_for_gpt() {
        let yaml = upstream_config_yaml(1, Path::new("/a"), "s", &ChildCredentials::default());
        let parsed: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        assert!(parsed["codex-api-key"].is_null());
        assert!(parsed["oauth-excluded-models"]["codex"].is_null());
        assert!(parsed["disable-image-generation"].is_null());
    }

    #[test]
    fn api_key_auth_serves_the_key_and_shuts_out_codex_logins() {
        let yaml = upstream_config_yaml(
            1,
            Path::new("/a"),
            "s",
            &ChildCredentials {
                muse: MuseMode::Standard,
                ..with_gpt(GptAuth::ApiKey, Some("sk-test"))
            },
        );
        let parsed: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        let keys = parsed["codex-api-key"].as_sequence().unwrap();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0]["api-key"], serde_yaml::Value::from("sk-test"));
        assert_eq!(
            keys[0]["base-url"],
            serde_yaml::Value::from("https://api.openai.com/v1")
        );
        assert_eq!(keys[0]["alpha-search"], serde_yaml::Value::from(true));
        assert_eq!(
            parsed["oauth-excluded-models"]["codex"][0],
            serde_yaml::Value::from("*")
        );
        // One mapping holds both exclusions; a second key would drop Meta's.
        assert_eq!(
            parsed["oauth-excluded-models"]["meta"][0],
            serde_yaml::Value::from("*-contributor")
        );
        assert_eq!(yaml.matches("oauth-excluded-models:").count(), 1);
        assert_eq!(
            parsed["disable-image-generation"],
            serde_yaml::Value::from(true)
        );

        // A missing key still shuts out the logins: the routes fail rather
        // than quietly spend the subscription.
        let yaml = upstream_config_yaml(1, Path::new("/a"), "s", &with_gpt(GptAuth::ApiKey, None));
        let parsed: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        assert!(parsed["codex-api-key"].is_null());
        assert_eq!(
            parsed["oauth-excluded-models"]["codex"][0],
            serde_yaml::Value::from("*")
        );
    }

    #[test]
    fn meta_exclusions_follow_the_muse_mode() {
        let excluded = |muse, gpt: GptAuth| {
            let credentials = ChildCredentials {
                muse,
                ..with_gpt(gpt, Some("sk-test"))
            };
            let yaml = upstream_config_yaml(1, Path::new("/a"), "s", &credentials);
            assert!(
                yaml.matches("oauth-excluded-models:").count() <= 1,
                "{yaml}"
            );
            let parsed: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
            parsed["oauth-excluded-models"].clone()
        };
        let list = |pattern: &str| serde_yaml::Value::from(vec![pattern]);
        // Off: no Meta model at all, so `auto` and a left-behind login reach
        // none. Standard: no Contributor-mode model. Contributor: no
        // exclusion, so the -contributor IDs are served.
        assert_eq!(
            excluded(MuseMode::Off, GptAuth::Subscription)["meta"],
            list("*")
        );
        assert_eq!(
            excluded(MuseMode::Standard, GptAuth::Subscription)["meta"],
            list("*-contributor")
        );
        assert!(excluded(MuseMode::Contributor, GptAuth::Subscription).is_null());
        let with_codex = excluded(MuseMode::Contributor, GptAuth::ApiKey);
        assert!(with_codex["meta"].is_null());
        assert_eq!(with_codex["codex"], list("*"));
    }

    #[test]
    fn prepare_managed_state_brings_meta_logins_in_line_with_the_muse_mode() {
        let root = tempfile::tempdir().unwrap();
        let dirs = Dirs::under(root.path());
        create_private_dir(&dirs.state_dir).unwrap();
        create_private_dir(&dirs.auth_dir()).unwrap();
        let login = dirs.auth_dir().join("meta-a@example.com.json");
        std::fs::write(&login, r#"{"type":"meta","api_key":"k"}"#).unwrap();
        let upstream = UpstreamConfig::default();
        let prepare = |muse| {
            let credentials = ChildCredentials {
                muse,
                ..ChildCredentials::default()
            };
            prepare_managed_state(&dirs, &upstream, &credentials).unwrap();
            let login: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&login).unwrap()).unwrap();
            login.get("headers").cloned()
        };
        assert_eq!(prepare(MuseMode::Standard), None);
        assert_eq!(
            prepare(MuseMode::Contributor),
            Some(serde_json::json!({
                "X-Tbh-Contributor-Mode": "$x-model-router-muse-contributor"
            }))
        );
        assert_eq!(prepare(MuseMode::Off), None);
        assert!(prepare(MuseMode::Contributor).is_some());
        assert_eq!(prepare(MuseMode::Standard), None);
    }

    fn test_provider(name: &str, routing_id: &str) -> OpenAiProvider {
        OpenAiProvider {
            name: name.to_string(),
            base_url: "https://api.example.com/v1".to_string(),
            api_key: Some("test-key".to_string()),
            models: vec![ProviderModel {
                name: format!("upstream/{routing_id}"),
                routing_id: routing_id.to_string(),
                display_name: routing_id.to_string(),
                ..Default::default()
            }],
        }
    }

    #[test]
    fn generated_yaml_parses_with_and_without_providers() {
        for providers in [
            Vec::new(),
            vec![
                test_provider("fireworks", "kimi-k2.7"),
                test_provider("together", "glm-5.2"),
            ],
        ] {
            let yaml = upstream_config_yaml(
                8317,
                std::path::Path::new("/tmp/auth"),
                "s3cret",
                &with_providers(providers.clone()),
            );
            let value: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
            assert_eq!(value["port"], serde_yaml::Value::from(8317));
            assert_eq!(value["auth-dir"], serde_yaml::Value::from("/tmp/auth"));
            assert_eq!(value["api-keys"][0], serde_yaml::Value::from("s3cret"));
            // The hardening the live experiments were validated with.
            assert_eq!(
                value["disable-claude-cloak-mode"],
                serde_yaml::Value::from(true)
            );
            assert_eq!(
                value["remote-management"]["disable-control-panel"],
                serde_yaml::Value::from(true)
            );
            assert_eq!(
                value["usage-statistics-enabled"],
                serde_yaml::Value::from(false)
            );
            assert_eq!(value["disable-cooling"], serde_yaml::Value::from(true));
            // With Muse off, Meta logins serve nothing.
            assert_eq!(
                value["oauth-excluded-models"]["meta"],
                serde_yaml::from_str::<serde_yaml::Value>("[\"*\"]").unwrap()
            );
            let compat = &value["openai-compatibility"];
            if providers.is_empty() {
                assert!(compat.is_null(), "no providers must mean no compat section");
                continue;
            }
            let entries = compat.as_sequence().unwrap();
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[0]["name"], serde_yaml::Value::from("fireworks"));
            assert_eq!(
                entries[0]["base-url"],
                serde_yaml::Value::from("https://api.example.com/v1")
            );
            assert_eq!(
                entries[0]["api-key-entries"][0]["api-key"],
                serde_yaml::Value::from("test-key")
            );
            assert_eq!(
                entries[0]["models"][0]["name"],
                serde_yaml::Value::from("upstream/kimi-k2.7")
            );
            assert_eq!(
                entries[0]["models"][0]["alias"],
                serde_yaml::Value::from("openai-compat--kimi-k2.7")
            );
            assert_eq!(
                entries[1]["models"][0]["alias"],
                serde_yaml::Value::from("openai-compat--glm-5.2")
            );
        }
    }

    #[test]
    fn keyless_providers_are_left_out_of_the_child_config() {
        let mut keyless = test_provider("keyless", "kimi-k2.7");
        keyless.api_key = None;
        let keyed = test_provider("keyed", "glm-5.2");
        let yaml = upstream_config_yaml(
            8317,
            Path::new("/tmp/auth"),
            "s",
            &with_providers(vec![keyless.clone(), keyed]),
        );
        let value: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        let entries = value["openai-compatibility"].as_sequence().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["name"], serde_yaml::Value::from("keyed"));

        let yaml = upstream_config_yaml(
            8317,
            Path::new("/tmp/auth"),
            "s",
            &with_providers(vec![keyless]),
        );
        let value: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        assert!(value["openai-compatibility"].is_null());
    }

    #[test]
    fn each_cyber_access_program_has_a_header_matched_rule() {
        let yaml = upstream_config_yaml(1, Path::new("/a"), "s", &ChildCredentials::default());
        let parsed: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        let rules: serde_json::Value =
            serde_yaml::from_value(parsed["payload"]["override"].clone()).unwrap();
        let rule = |program: &str| {
            serde_json::json!({
                "models": [{
                    "name": "*",
                    "protocol": "codex",
                    "headers": {"x-model-router-cyber-access": program},
                }],
                "params": {"access_programs.cyber": program},
            })
        };
        let cyber: Vec<&serde_json::Value> = rules
            .as_array()
            .unwrap()
            .iter()
            .filter(|rule| rule["params"].get("access_programs.cyber").is_some())
            .collect();
        assert_eq!(
            cyber,
            [
                &rule("standard"),
                &rule("daybreak_blue"),
                &rule("daybreak_red")
            ],
            "{yaml}"
        );
    }

    #[test]
    fn the_ultrafast_rule_is_one_header_matched_rule_beside_the_pins() {
        let mut provider = test_provider("openrouter", "glm-5.2");
        provider.models[0].pinned_providers = Some(vec!["decart".to_string()]);
        for providers in [vec![], vec![provider]] {
            let credentials = with_providers(providers.clone());
            let yaml = upstream_config_yaml(1, Path::new("/a"), "s", &credentials);
            let parsed: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
            let rules = parsed["payload"]["override"].as_sequence().unwrap();
            assert_eq!(rules.len(), 4, "{yaml}");
            let rule: serde_json::Value = serde_yaml::from_value(rules[0].clone()).unwrap();
            assert_eq!(
                rule,
                serde_json::json!({
                    "models": [
                        {
                            "name": "gpt-6.2-sol",
                            "protocol": "codex",
                            "headers": {"x-model-router-service-tier": "ultrafast"},
                        },
                        {
                            "name": "gpt-6.2-astra",
                            "protocol": "codex",
                            "headers": {"x-model-router-service-tier": "ultrafast"},
                        },
                        {
                            "name": "gpt-6.1-sol",
                            "protocol": "codex",
                            "headers": {"x-model-router-service-tier": "ultrafast"},
                        },
                        {
                            "name": "gpt-6-astra",
                            "protocol": "codex",
                            "headers": {"x-model-router-service-tier": "ultrafast"},
                        },
                    ],
                    "params": {"service_tier": "ultrafast"},
                }),
                "{yaml}"
            );
            assert_eq!(
                parsed["payload"]["override-raw"]
                    .as_sequence()
                    .map(Vec::len),
                (!providers.is_empty()).then_some(1),
                "{yaml}"
            );
        }
    }

    #[test]
    fn claude_requests_reach_codex_xai_meta_and_gemini_without_an_output_cap() {
        let yaml = upstream_config_yaml(1, Path::new("/a"), "s", &with_providers(vec![]));
        let parsed: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        let rules: serde_json::Value =
            serde_yaml::from_value(parsed["payload"]["filter"].clone()).unwrap();
        assert_eq!(
            rules,
            serde_json::json!([
                {
                    "models": [
                        {"name": "*", "protocol": "codex", "from-protocol": "claude"},
                        {"name": "*", "protocol": "meta", "from-protocol": "claude"},
                    ],
                    "params": ["max_output_tokens"],
                },
                {
                    "models": [{"name": "*", "protocol": "gemini", "from-protocol": "claude"}],
                    "params": ["generationConfig.maxOutputTokens"],
                },
            ]),
            "{yaml}"
        );
    }

    fn with_gemini(enabled: bool, api_key: Option<&str>) -> ChildCredentials {
        ChildCredentials {
            gemini: GeminiConfig {
                enabled,
                api_key: api_key.map(str::to_string),
                allow_free_tier: false,
            },
            ..ChildCredentials::default()
        }
    }

    #[test]
    fn the_gemini_key_is_declared_only_when_enabled_with_a_key_and_only_for_built_in_models() {
        let mut pointed_elsewhere = with_gemini(true, None);
        pointed_elsewhere.test.gemini_base_url = Some("http://127.0.0.1:1".to_string());
        for credentials in [
            ChildCredentials::default(),
            with_gemini(true, None),
            // A key left in secrets.toml after the family was turned off.
            with_gemini(false, Some("AIza-test")),
            // A test's stand-in for Google adds to the entry, never makes one.
            pointed_elsewhere,
        ] {
            let yaml = upstream_config_yaml(1, Path::new("/a"), "s", &credentials);
            let parsed: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
            assert!(parsed["gemini-api-key"].is_null(), "{yaml}");
            assert!(!yaml.contains("AIza-test"), "{yaml}");
        }

        let yaml = upstream_config_yaml(
            1,
            Path::new("/a"),
            "s",
            &with_gemini(true, Some("AIza-test")),
        );
        let parsed: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        let entries: serde_json::Value =
            serde_yaml::from_value(parsed["gemini-api-key"].clone()).unwrap();
        let levels = serde_json::json!({"levels": ["low", "medium", "high"]});
        let with_xhigh = serde_json::json!({"levels": ["low", "medium", "high", "xhigh"]});
        assert_eq!(
            entries,
            serde_json::json!([{
                "api-key": "AIza-test",
                // No base-url: the child's default is Google's API. The
                // explicit list is all the key serves.
                "models": [
                    {"name": "gemini-4-neon", "alias": "gemini-4-neon", "thinking": with_xhigh},
                    {"name": "gemini-4-argon", "alias": "gemini-4-argon", "thinking": levels},
                    {"name": "gemini-4-carbon", "alias": "gemini-4-carbon", "thinking": levels},
                    {"name": "gemini-4-hydrogen", "alias": "gemini-4-hydrogen",
                     "thinking": with_xhigh},
                ],
            }]),
            "{yaml}"
        );
        assert!(parsed["oauth-excluded-models"]["gemini"].is_null());
    }

    #[test]
    fn pinned_models_get_one_payload_rule_each_and_unpinned_askers_are_left_out() {
        let mut provider = test_provider("openrouter", "glm-5.2");
        provider.base_url = "https://openrouter.ai/api/v1".to_string();
        provider.models[0].min_context_window = Some(1_000_000);
        provider.models[0].pinned_providers =
            Some(vec!["decart".to_string(), "fireworks".to_string()]);
        provider.models.push(ProviderModel {
            name: "moonshotai/kimi-k3".to_string(),
            routing_id: "kimi-k3".to_string(),
            display_name: "Kimi K3".to_string(),
            ..Default::default()
        });
        let yaml = upstream_config_yaml(
            1,
            std::path::Path::new("/a"),
            "s",
            &with_providers(vec![provider.clone()]),
        );
        let parsed: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        let rules = parsed["payload"]["override-raw"].as_sequence().unwrap();
        assert_eq!(rules.len(), 1, "one rule for the one pinned model");
        assert_eq!(
            rules[0]["models"][0]["name"],
            serde_yaml::Value::from("openai-compat--glm-5.2")
        );
        assert_eq!(
            rules[0]["models"][0]["protocol"],
            serde_yaml::Value::from("openai")
        );
        assert_eq!(
            rules[0]["params"]["provider"],
            serde_yaml::Value::from(r#"{"only":["decart","fireworks"]}"#)
        );
        assert_eq!(
            parsed["openai-compatibility"][0]["models"]
                .as_sequence()
                .unwrap()
                .len(),
            2
        );

        // The pinned model loses its selection (fail closed): it is gone
        // from the models list, the rule with it, the other model stays.
        provider.models[0].pinned_providers = None;
        let yaml = upstream_config_yaml(
            1,
            std::path::Path::new("/a"),
            "s",
            &with_providers(vec![provider.clone()]),
        );
        let parsed: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        assert!(parsed["payload"]["override-raw"].is_null());
        let models = parsed["openai-compatibility"][0]["models"]
            .as_sequence()
            .unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(
            models[0]["alias"],
            serde_yaml::Value::from("openai-compat--kimi-k3")
        );

        // Nothing served on the provider: no entry at all, no empty list.
        provider.models.truncate(1);
        let yaml = upstream_config_yaml(
            1,
            std::path::Path::new("/a"),
            "s",
            &with_providers(vec![provider]),
        );
        let parsed: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        assert!(parsed["openai-compatibility"].is_null());
    }

    #[test]
    fn hostile_scalars_survive_yaml_round_trip() {
        let hostile = [
            "quo\"te",
            "back\\slash",
            "colon: hash # dash - question ?",
            "  leading and trailing  ",
            "uni\u{e9}code \u{1f980}",
            "line\nfeed\ttab",
            "del\u{7f}c1\u{9f}",
            "literal backslash-u \\u007f stays literal",
        ];
        // Validation rejects some of these in real configs; the emitter must
        // stay correct regardless so safety never depends on two layers
        // agreeing.
        let mut provider = test_provider("p", "r");
        for value in hostile {
            provider.api_key = Some(value.to_string());
            provider.models[0].name = value.to_string();
            let mut credentials = with_gpt(GptAuth::ApiKey, Some(value));
            credentials.providers = vec![provider.clone()];
            credentials.gemini = with_gemini(true, Some(value)).gemini;
            let yaml = upstream_config_yaml(1, std::path::Path::new(value), value, &credentials);
            let parsed: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
            assert_eq!(
                parsed["auth-dir"],
                serde_yaml::Value::from(value),
                "{value}"
            );
            assert_eq!(
                parsed["api-keys"][0],
                serde_yaml::Value::from(value),
                "{value}"
            );
            assert_eq!(
                parsed["openai-compatibility"][0]["api-key-entries"][0]["api-key"],
                serde_yaml::Value::from(value),
                "{value}"
            );
            assert_eq!(
                parsed["openai-compatibility"][0]["models"][0]["name"],
                serde_yaml::Value::from(value),
                "{value}"
            );
            assert_eq!(
                parsed["codex-api-key"][0]["api-key"],
                serde_yaml::Value::from(value),
                "{value}"
            );
            assert_eq!(
                parsed["gemini-api-key"][0]["api-key"],
                serde_yaml::Value::from(value),
                "{value}"
            );
        }
    }

    #[test]
    fn prepare_managed_state_writes_providers_to_disk() {
        let root = tempfile::tempdir().unwrap();
        let dirs = dirs_with_fake_upstream(root.path(), "ready");
        let upstream = UpstreamConfig::default();
        let providers = vec![test_provider("fireworks", "kimi-k2.7")];
        let paths = prepare_managed_state(&dirs, &upstream, &with_providers(providers)).unwrap();
        let on_disk = std::fs::read_to_string(&paths.upstream_config).unwrap();
        let parsed: serde_yaml::Value = serde_yaml::from_str(&on_disk).unwrap();
        assert_eq!(
            parsed["openai-compatibility"][0]["models"][0]["alias"],
            serde_yaml::Value::from("openai-compat--kimi-k2.7")
        );
        // Regenerating without providers removes the section (stale provider
        // config must not survive a config edit + restart).
        let paths = prepare_managed_state(&dirs, &upstream, &ChildCredentials::default()).unwrap();
        let on_disk = std::fs::read_to_string(&paths.upstream_config).unwrap();
        let parsed: serde_yaml::Value = serde_yaml::from_str(&on_disk).unwrap();
        assert!(parsed["openai-compatibility"].is_null());
    }

    fn fast_tuning() -> Tuning {
        Tuning {
            readiness_timeout: Duration::from_millis(300),
            readiness_poll: Duration::from_millis(50),
            backoff_initial: Duration::from_millis(50),
            backoff_max: Duration::from_millis(100),
            backoff_reset_uptime: Duration::from_mins(1),
        }
    }

    /// Tuning for tests whose child is expected to become ready: under a
    /// loaded machine a 300ms readiness window can expire before the child
    /// even binds, sending the supervisor into kill/backoff/respawn cycles.
    fn ready_tuning() -> Tuning {
        Tuning {
            readiness_timeout: Duration::from_secs(10),
            ..fast_tuning()
        }
    }

    /// Polls `condition` until it holds or a deadline generous enough for a
    /// heavily loaded machine passes. Returns whether it held.
    async fn wait_for(mut condition: impl AsyncFnMut() -> bool) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            if condition().await {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn dirs_with_fake_upstream(root: &std::path::Path, mode: &str) -> Dirs {
        let dirs = Dirs::under(root);
        let binary = dirs.upstream_binary(crate::acquire::UPSTREAM_VERSION);
        std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&dirs.state_dir).unwrap();
        std::fs::write(dirs.state_dir.join("test-mode"), mode).unwrap();
        std::fs::copy(fake_upstream_binary(), &binary).unwrap();
        dirs
    }

    fn fake_upstream_binary() -> &'static Path {
        static BINARY: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        BINARY.get_or_init(|| {
            let root = tempfile::Builder::new()
                .prefix("model-router-fake-upstream")
                .tempdir()
                .unwrap()
                .keep();
            let source = root.join("fake-upstream.rs");
            let binary = root.join("fake-upstream");
            std::fs::write(&source, FAKE_UPSTREAM_SOURCE).unwrap();
            let output = std::process::Command::new("rustc")
                .args(["--edition=2024", "-O"])
                .arg(&source)
                .arg("-o")
                .arg(&binary)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "failed to compile fake upstream: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            binary
        })
    }

    const FAKE_UPSTREAM_SOURCE: &str = r#"
use std::fs::{self, OpenOptions};
use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::path::PathBuf;
use std::time::Duration;

unsafe extern "C" { fn signal(signal: i32, handler: usize) -> usize; }

fn main() {
    let args = std::env::args_os().collect::<Vec<_>>();
    let config = args.windows(2).find(|pair| pair[0] == "-config")
        .map(|pair| PathBuf::from(&pair[1])).expect("-config path");
    let state = config.parent().expect("state dir");
    let mode = fs::read_to_string(state.join("test-mode")).expect("test mode");
    // Install the SIGTERM-ignore handler BEFORE the pid becomes observable:
    // tests synchronize on child-pid, and shutdown must find a child that
    // already ignores SIGTERM or the SIGKILL escalation is never exercised.
    if mode.trim() == "ignore" {
        unsafe { signal(15, 1); }
    }
    writeln!(OpenOptions::new().create(true).append(true)
        .open(state.join("spawns")).unwrap(), "{}", std::process::id()).unwrap();
    fs::write(state.join("child-pid"), std::process::id().to_string()).unwrap();
    if mode.trim() != "ready" {
        loop { std::thread::sleep(Duration::from_secs(60)); }
    }
    let yaml = fs::read_to_string(config).unwrap();
    let port = yaml.lines().find_map(|line| line.strip_prefix("port: "))
        .unwrap().parse::<u16>().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", port)).unwrap();
    for stream in listener.incoming() {
        let mut stream = stream.unwrap();
        let mut request = [0_u8; 4096];
        let _ = stream.read(&mut request);
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").unwrap();
    }
}
"#;

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    #[tokio::test]
    async fn live_but_unready_child_is_terminated_and_respawned() {
        let root = tempfile::tempdir().unwrap();
        // A child that runs but never serves the port: readiness must time
        // out, the supervisor must kill it and spawn a fresh one.
        let dirs = dirs_with_fake_upstream(root.path(), "unready");
        let spawn_log = dirs.state_dir.join("spawns");
        let upstream = UpstreamConfig {
            port: free_port(),
            ..UpstreamConfig::default()
        };
        let supervisor =
            Supervisor::start(&dirs, &upstream, ChildCredentials::default(), fast_tuning())
                .unwrap();
        let handle = supervisor.handle();
        let restarted = wait_for(async || {
            std::fs::read_to_string(&spawn_log)
                .unwrap_or_default()
                .lines()
                .count()
                >= 2
        })
        .await;
        assert!(!handle.is_ready());
        assert!(
            restarted,
            "expected the hung child to be restarted, saw {} spawn(s)",
            std::fs::read_to_string(&spawn_log)
                .unwrap_or_default()
                .lines()
                .count()
        );
        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn shutdown_never_leaves_a_live_child() {
        let root = tempfile::tempdir().unwrap();
        // A child that ignores SIGTERM: shutdown must escalate to SIGKILL
        // and never return with the process alive.
        let dirs = dirs_with_fake_upstream(root.path(), "ignore");
        let pid_file = dirs.state_dir.join("child-pid");
        let upstream = UpstreamConfig {
            port: free_port(),
            ..UpstreamConfig::default()
        };
        // The generous readiness timeout keeps the supervisor's own
        // readiness-expiry terminate from killing the child first, which
        // would let the assertion pass without exercising shutdown at all.
        let supervisor = Supervisor::start(
            &dirs,
            &upstream,
            ChildCredentials::default(),
            ready_tuning(),
        )
        .unwrap();
        // Wait until a spawned child is observably LIVE (a fixed sleep can
        // miss the spawn under load, passing vacuously); the fake installs
        // its SIGTERM-ignore handler before publishing its pid, so a live
        // pid here guarantees shutdown must escalate to SIGKILL.
        let child_pid = async || {
            std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|text| text.trim().parse::<i32>().ok())
        };
        assert!(
            wait_for(async || {
                child_pid()
                    .await
                    .is_some_and(|pid| process_is_live(pid).unwrap_or(false))
            })
            .await,
            "child never spawned"
        );
        supervisor.shutdown().await;
        let pid = child_pid().await.unwrap();
        assert!(
            !process_is_live(pid).unwrap_or(false),
            "child {pid} survived shutdown"
        );
    }

    #[tokio::test]
    async fn occupied_port_prevents_any_spawn() {
        let root = tempfile::tempdir().unwrap();
        let dirs = dirs_with_fake_upstream(root.path(), "unready");
        let spawn_log = dirs.state_dir.join("spawns");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream = UpstreamConfig {
            port: listener.local_addr().unwrap().port(),
            ..UpstreamConfig::default()
        };
        let supervisor =
            Supervisor::start(&dirs, &upstream, ChildCredentials::default(), fast_tuning())
                .unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(
            !spawn_log.exists(),
            "the supervisor must never spawn while a foreign listener holds the port"
        );
        assert!(!supervisor.handle().is_ready());
        supervisor.shutdown().await;
        drop(listener);
    }

    #[tokio::test]
    async fn recorded_leaked_child_is_reaped_and_respawned() {
        let root = tempfile::tempdir().unwrap();
        let dirs = dirs_with_fake_upstream(root.path(), "ready");
        let upstream = UpstreamConfig {
            port: free_port(),
            ..UpstreamConfig::default()
        };
        let paths = prepare_managed_state(&dirs, &upstream, &ChildCredentials::default()).unwrap();
        let binary = dirs.upstream_binary(crate::acquire::UPSTREAM_VERSION);
        let mut leaked = spawn_child(&binary, &paths).await.unwrap();
        let leaked_pid = i32::try_from(leaked.id().unwrap()).unwrap();
        let mut record =
            persist_minimal_spawned_child(&dirs, &binary, &leaked, Some(leaked_pid)).unwrap();
        enrich_spawned_child_record(&dirs, &mut leaked, &mut record)
            .await
            .unwrap();
        assert!(wait_for(async || port_in_use(upstream.port).await).await);

        let supervisor = Supervisor::start(
            &dirs,
            &upstream,
            ChildCredentials::default(),
            ready_tuning(),
        )
        .unwrap();
        let replaced = wait_for(async || {
            std::fs::read_to_string(dirs.state_dir.join("spawns"))
                .unwrap_or_default()
                .lines()
                .count()
                >= 2
                && supervisor.handle().is_ready()
        })
        .await;
        assert!(replaced, "fresh child never became ready");
        leaked.wait().await.unwrap();
        assert_ne!(
            std::fs::read_to_string(dirs.state_dir.join("child-pid"))
                .unwrap()
                .trim()
                .parse::<i32>()
                .unwrap(),
            leaked_pid
        );
        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn minimal_recorded_child_is_reaped() {
        let root = tempfile::tempdir().unwrap();
        let dirs = dirs_with_fake_upstream(root.path(), "ready");
        let upstream = UpstreamConfig {
            port: free_port(),
            ..UpstreamConfig::default()
        };
        let paths = prepare_managed_state(&dirs, &upstream, &ChildCredentials::default()).unwrap();
        let binary = dirs.upstream_binary(crate::acquire::UPSTREAM_VERSION);
        let mut leaked = spawn_child(&binary, &paths).await.unwrap();
        let leaked_pid = i32::try_from(leaked.id().unwrap()).unwrap();
        let record =
            persist_minimal_spawned_child(&dirs, &binary, &leaked, Some(leaked_pid)).unwrap();
        assert_eq!(record.start_time, None);
        assert!(wait_for(async || port_in_use(upstream.port).await).await);

        assert!(reap_recorded_child(&dirs, upstream.port).await);
        leaked.wait().await.unwrap();
        assert!(!dirs.upstream_child_file().exists());
    }

    #[tokio::test]
    async fn dead_pid_child_record_is_cleared() {
        let root = tempfile::tempdir().unwrap();
        let dirs = dirs_with_fake_upstream(root.path(), "unready");
        let upstream = UpstreamConfig {
            port: free_port(),
            ..UpstreamConfig::default()
        };
        let paths = prepare_managed_state(&dirs, &upstream, &ChildCredentials::default()).unwrap();
        let binary = dirs.upstream_binary(crate::acquire::UPSTREAM_VERSION);
        let mut child = spawn_child(&binary, &paths).await.unwrap();
        let child_pid = i32::try_from(child.id().unwrap()).unwrap();
        persist_minimal_spawned_child(&dirs, &binary, &child, Some(child_pid)).unwrap();
        child.kill().await.unwrap();
        let _ = child.wait().await;

        assert!(!reap_recorded_child(&dirs, upstream.port).await);
        assert!(!dirs.upstream_child_file().exists());
    }

    #[tokio::test]
    async fn identity_mismatch_is_never_killed_or_adopted() {
        let root = tempfile::tempdir().unwrap();
        let dirs = dirs_with_fake_upstream(root.path(), "unready");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream = UpstreamConfig {
            port: listener.local_addr().unwrap().port(),
            ..UpstreamConfig::default()
        };
        let mut foreign = tokio::process::Command::new("sleep");
        foreign.arg("60").process_group(0);
        let mut foreign = foreign.spawn().unwrap();
        let foreign_pid = i32::try_from(foreign.id().unwrap()).unwrap();
        let identity = process_identity(foreign_pid).unwrap();
        let mismatched = ChildRecord {
            format_version: 1,
            pid: foreign_pid,
            pgid: foreign_pid,
            executable: fs::canonicalize(dirs.upstream_binary(crate::acquire::UPSTREAM_VERSION))
                .unwrap(),
            start_time: Some(identity.start_time),
        };
        write_private_atomic(
            &dirs.upstream_child_file(),
            &serde_json::to_vec(&mismatched).unwrap(),
        )
        .unwrap();

        let supervisor =
            Supervisor::start(&dirs, &upstream, ChildCredentials::default(), fast_tuning())
                .unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(
            foreign.try_wait().unwrap().is_none(),
            "mismatched process was killed"
        );
        assert!(
            port_in_use(upstream.port).await,
            "foreign listener was disturbed"
        );
        assert!(!dirs.state_dir.join("spawns").exists());
        assert!(
            dirs.upstream_child_file().exists(),
            "ambiguous live-process records must be preserved"
        );
        supervisor.shutdown().await;
        foreign.kill().await.unwrap();
        let _ = foreign.wait().await;
    }

    #[tokio::test]
    async fn child_record_is_cleared_after_clean_terminate() {
        let root = tempfile::tempdir().unwrap();
        let dirs = dirs_with_fake_upstream(root.path(), "ready");
        let upstream = UpstreamConfig {
            port: free_port(),
            ..UpstreamConfig::default()
        };
        let supervisor = Supervisor::start(
            &dirs,
            &upstream,
            ChildCredentials::default(),
            ready_tuning(),
        )
        .unwrap();
        assert!(
            wait_for(async || {
                supervisor.handle().is_ready() && dirs.upstream_child_file().exists()
            })
            .await,
            "child never became ready with a persisted record"
        );

        supervisor.shutdown().await;

        assert!(!dirs.upstream_child_file().exists());
    }
}
