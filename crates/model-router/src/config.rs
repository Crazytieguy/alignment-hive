//! The TOML config and its sibling `secrets.toml`: schema, loading,
//! validation, and the commented template. Every construction path must end
//! in [`Config::prepare`], which rebuilds the generated routes (built-in
//! Grok, Muse and Gemini, one per `[[openai-providers]]` model, the `-fast`
//! twins) and enforces the safety invariants, such as loopback-only binding,
//! a loopback external upstream (the GPT credential boundary) and Muse's
//! Standard mode. The built-in routes live
//! in [`catalog`].

use std::collections::{BTreeMap, HashSet};
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use serde::Deserialize;
use serde_inline_default::serde_inline_default;

use crate::client_window::{EnvSetting, Undeclared, UsageScale, client_context_window};
use crate::cyber_access::CyberAccess;

mod catalog;

#[cfg(test)]
pub(crate) use catalog::GPT_CONTEXT_WINDOW;
pub(crate) use catalog::{
    CODEX_DEFAULT_CONTEXT_WINDOW, FAST, GEMINI_MODELS, GEMINI_PROBE_FALLBACK_MODEL,
    GEMINI_PROBE_MODEL, GEMINI_SEARCH_MODEL, MUSE_WONDER_FULL, RETIRED_FAST, RETIRED_TWIN_MODELS,
    RETIRED_ULTRAFAST, SHIPPED_GPT_ROUTES, ULTRAFAST, ULTRAFAST_MODELS, codex_default_window,
    codex_display_name, fast_twin_id, forces_text_on_compaction, gemini_thinking_levels,
    has_fast_tier, has_gemini_free_tier, is_built_in_gpt_route, is_built_in_route,
    is_codex_native_model, is_muse_contributor_model, is_superseded_gpt_route, names_auto_model,
    names_gemini_model, names_muse_model, names_muse_wonder_full, overflow_dialect,
    retired_successor, shipped_picker_rows, superseded_codex_windows, twin_of,
};
use catalog::{
    GEMINI_CONTEXT_WINDOW, GROK_CONTEXT_WINDOW, GROK_MODELS, MUSE_CONTEXT_WINDOW,
    MUSE_CONTRIBUTOR_SUFFIX, MUSE_MODELS, built_in_routes, default_models,
    is_built_in_gemini_model, names_claude_model, names_grok_model,
};

/// The single supported upstream name: the managed/external `CLIProxyAPI`
/// gateway. Renamed from `codex` in 0.1.3 (the upstream carries more than
/// Codex traffic now); `codex` is accepted as a deprecated alias at load.
pub const CLIPROXY_UPSTREAM: &str = "cliproxy";
const LEGACY_UPSTREAM: &str = "codex";

/// Namespace prefix for the internal `CLIProxyAPI` model aliases derived from
/// `[[openai-providers]]` entries. Guarantees derived aliases can never
/// collide with native upstream model IDs; never user-visible. No `/` — that
/// character has provider-prefix semantics in `CLIProxyAPI` model IDs.
const DERIVED_ALIAS_PREFIX: &str = "openai-compat--";

/// A model ID split at `CLIProxyAPI`'s `model(effort)` grammar: the base
/// model ID, and the effort a hand-written route pinned there, if any.
/// Model-list lookups compare the base; on Grok routes a pinned effort
/// replaces the per-request one (`routing::effort_qualified_model`).
#[must_use]
pub fn split_effort_suffix(model: &str) -> (&str, Option<&str>) {
    model
        .strip_suffix(')')
        .and_then(|rest| rest.rsplit_once('('))
        .map_or((model, None), |(base, effort)| (base, Some(effort)))
}

/// Time bounds on the vendor-native (xAI, Meta) search side call.
///
/// Deliberately no concurrency cap: how many searches may run at once is the
/// user's own subscription's business, and a parallel sweep should meet that
/// limit rather than an invented local one.
///
/// Public only so tests can shrink these; production always uses [`Default`].
#[derive(Clone, Copy, Debug)]
pub struct NativeSearchLimits {
    /// How long the request handler WAITS for sources. Never cancels the
    /// upstream read — see `proxy::SearchStreams`.
    pub harvest_timeout: std::time::Duration,
    /// Upper bound on reading a stream to its end, so a wedged upstream
    /// cannot pin a worker for the process's lifetime.
    pub drain_timeout: std::time::Duration,
}

impl Default for NativeSearchLimits {
    fn default() -> Self {
        Self {
            // Sources are measured at 3–5s on xAI and ~2s on Meta; this only
            // bounds a wedged upstream, and is still far under the 20–70s
            // legacy LLM path.
            harvest_timeout: std::time::Duration::from_secs(45),
            drain_timeout: std::time::Duration::from_mins(3),
        }
    }
}

/// Which vendor family serves a route: what the model *is*, which the effort
/// suffix, the overflow dialect, the search backend, and the family label in
/// logs and captures care about. Where a request is *sent* (Anthropic or the
/// `CLIProxyAPI` child) is a separate question, answered by whether a route
/// matched at all.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ModelFamily {
    /// Codex-native slugs.
    #[default]
    Gpt,
    /// xAI models reached through the child's xAI OAuth.
    Grok,
    /// Meta models reached through the child's Meta (Muse Code) OAuth.
    Muse,
    /// Google models reached with an AI Studio API key in the child's
    /// config.
    Gemini,
    /// Routes derived from `[[openai-providers]]`.
    OpenAiCompat,
}

impl ModelFamily {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Gpt => "gpt",
            Self::Grok => "grok",
            Self::Muse => "muse",
            Self::Gemini => "gemini",
            Self::OpenAiCompat => "openai-compat",
        }
    }

    /// Whether requested effort must ride the model ID as `CLIProxyAPI`'s
    /// `model(effort)` suffix (see [`crate::routing::effort_qualified_model`]).
    /// The xAI path drops `output_config.effort`; the Meta path maps it
    /// to `reasoning.effort` one to one, `max` included (measured against
    /// `CLIProxyAPI` 8.0.30). The Gemini translator reads the field only
    /// under adaptive thinking, where the suffix always becomes a
    /// `thinkingLevel` (the supervisor's real-child test holds it to that).
    ///
    /// Matched exhaustively on purpose: a new family must decide.
    #[must_use]
    pub const fn effort_via_model_suffix(self) -> bool {
        match self {
            Self::Grok | Self::Gemini => true,
            Self::Gpt | Self::Muse | Self::OpenAiCompat => false,
        }
    }

    /// The maker the identity block names ([`crate::identity::identity_text`]),
    /// only where the models misattribute it without one: Muse Wonder said it
    /// was "created by Muse" in both live identity runs, while GPT, Grok and
    /// Gemini name their makers unprompted.
    #[must_use]
    pub const fn maker(self) -> Option<&'static str> {
        match self {
            Self::Muse => Some("Meta"),
            Self::Gpt | Self::Grok | Self::Gemini | Self::OpenAiCompat => None,
        }
    }

    /// Whether the backend rejects every `tool_choice` but `auto`. Meta
    /// answers `none`, `required` and named choices with a 400 ("only
    /// `\"auto\"` is supported for `tool_choice`", measured 2026-10-15).
    ///
    /// Matched exhaustively on purpose: a new family must decide.
    #[must_use]
    pub const fn tool_choice_auto_only(self) -> bool {
        match self {
            Self::Muse => true,
            Self::Gpt | Self::Grok | Self::Gemini | Self::OpenAiCompat => false,
        }
    }

    /// Whether the backend may reject a replayed reasoning item that no
    /// assistant message or function call follows before the next message,
    /// so thinking left unanswered in the history is dropped
    /// ([`crate::reasoning_order`]). Meta documents it as a 400 (not enforced
    /// live on 2026-10-19); the child replays no foreign reasoning to the
    /// others. Never Gemini: the child carries a Gemini tool call's thought
    /// signature in an empty thinking block, and the call's carriers must
    /// reach it untouched.
    ///
    /// Matched exhaustively on purpose: a new family must decide.
    #[must_use]
    pub const fn rejects_unanswered_reasoning(self) -> bool {
        match self {
            Self::Muse => true,
            Self::Gpt | Self::Grok | Self::Gemini | Self::OpenAiCompat => false,
        }
    }

    /// Whether the child streams a reply's text as a content block per
    /// upstream chunk, which the router joins ([`crate::text_blocks`]). Its
    /// Gemini translator does (`CLIProxyAPI` 8.0.69); a GPT reply's text
    /// arrives as one block.
    ///
    /// Matched exhaustively on purpose: a new family must decide.
    #[must_use]
    pub const fn streams_text_in_pieces(self) -> bool {
        match self {
            Self::Gemini => true,
            Self::Gpt | Self::Grok | Self::Muse | Self::OpenAiCompat => false,
        }
    }

    /// Whether a cache mark inside a user message becomes a message boundary
    /// ([`crate::cache_marks`]), where the backend caches only up to message
    /// ends and the request's end. Measured on the Codex backend; the
    /// others' caching is unmeasured.
    ///
    /// Matched exhaustively on purpose: a new family must decide.
    #[must_use]
    pub const fn splits_messages_at_cache_marks(self) -> bool {
        match self {
            Self::Gpt => true,
            Self::Grok | Self::Muse | Self::Gemini | Self::OpenAiCompat => false,
        }
    }

    /// Whether a tool Claude Code adds mid-conversation, in a system
    /// message's `tool_addition` block, stays in the history for the child
    /// to write as an append-only `additional_tools` item, instead of being
    /// declared in `tools[]` ([`crate::tool_changes`]). The Codex backend
    /// takes the item (the child's Codex translator writes it since 8.0.48),
    /// and from GPT-6.2 drops the reasoning items that precede a change to
    /// `tools`. xAI accepts no such item (the child folds one back into
    /// `tools`), Meta is unmeasured, and Chat Completions and Gemini's
    /// `generateContent` have none. Every family has `tool_removal` folded
    /// by the router: no translator of the child reads it.
    ///
    /// Matched exhaustively on purpose: a new family must decide.
    #[must_use]
    pub const fn appends_tool_additions(self) -> bool {
        match self {
            Self::Gpt => true,
            Self::Grok | Self::Muse | Self::Gemini | Self::OpenAiCompat => false,
        }
    }
}

// No `Debug` outside tests: `ingress_token` and the providers' keys must not
// reach a log through `{:?}`.
#[serde_inline_default]
#[derive(Clone, Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Config {
    /// Listening address. Only loopback addresses are accepted.
    #[serde_inline_default(IpAddr::V4(Ipv4Addr::LOCALHOST))]
    pub bind_address: IpAddr,

    /// Listening TCP port.
    #[serde_inline_default(8787)]
    pub port: u16,

    /// Anthropic API base URL.
    #[serde_inline_default("https://api.anthropic.com".to_string())]
    pub anthropic_upstream_base: String,

    /// Named model upstreams. Only `cliproxy` is supported today (`codex` is
    /// the accepted deprecated alias).
    #[serde_inline_default(default_upstreams())]
    pub upstreams: BTreeMap<String, UpstreamConfig>,

    /// Maximum accepted inbound request-body size in bytes.
    #[serde_inline_default(100 * 1024 * 1024)]
    pub max_request_body_bytes: usize,

    /// Ingress token: requests are only accepted under the `/t/<token>/`
    /// path prefix, so other local processes cannot use the routed Codex
    /// credential. When absent, `serve` loads a create-once random token
    /// from the state dir.
    pub ingress_token: Option<String>,

    /// Exact model routing allowlist: the built-in GPT routes with
    /// `[[model-overrides]]` merged on. Resolved by [`Config::prepare`] (from
    /// the deprecated `[[models]]` block instead of the built-ins when the
    /// config has one); never read from TOML under this name.
    #[serde(skip, default = "default_models")]
    pub models: Vec<ModelRoute>,

    /// Deprecated `[[models]]`: a full route list that replaces the built-in
    /// routes wholesale, so a list written before a route existed silently
    /// drops it. Still honoured, with a doctor warning; [`Config::prepare`]
    /// moves it into [`Self::models`].
    #[serde(default, rename = "models")]
    pub legacy_models: Option<Vec<ModelRoute>>,

    /// Set by [`Config::prepare`] when the routes came from a deprecated
    /// `[[models]]` block rather than the built-ins.
    #[serde(skip)]
    pub legacy_models_block: bool,

    /// `[[model-overrides]]`: merged onto the built-in routes by routing-id.
    /// An entry naming a built-in route changes only the fields it sets; one
    /// with a new routing-id adds a route. [`Config::prepare`] folds them
    /// into [`Self::models`].
    #[serde(default)]
    pub model_overrides: Vec<ModelOverride>,

    /// OpenAI-compatible providers exposed through the managed `CLIProxyAPI`
    /// child (Fireworks, Together, ...). Empty by default.
    #[serde(default, rename = "openai-providers")]
    pub openai_providers: Vec<OpenAiProvider>,

    /// Optional Grok (xAI) family. Disabled by default: an install that
    /// never opts in keeps exactly today's routes and doctor checks.
    #[serde(default)]
    pub grok: GrokConfig,

    /// How the built-in GPT routes authenticate: the Codex subscription
    /// login (default) or an `OpenAI` API key.
    #[serde(default)]
    pub gpt: GptConfig,

    /// Optional Muse (Meta) family. Disabled by default, like `[grok]`.
    #[serde(default)]
    pub muse: MuseConfig,

    /// Optional Gemini (Google) family, on an AI Studio API key. Disabled
    /// by default, like `[grok]`.
    #[serde(default)]
    pub gemini: GeminiConfig,

    /// Optional request/response capture settings.
    #[serde(default)]
    pub capture: CaptureConfig,

    /// `WebSearch` sub-call handling; see [`crate::websearch`].
    #[serde(default)]
    pub web_search: WebSearchConfig,

    /// The experimental router-side auto-mode classifier; see
    /// [`crate::auto_mode`]. Off by default.
    #[serde(default)]
    pub auto_mode_classifier: AutoModeClassifierConfig,

    /// The HTTPS-proxy front's CA and credential (the CONNECT handling in
    /// [`crate::proxy`]), loaded by `serve`. `None` while the CA cannot be
    /// loaded: Claude Code's own tunnels are refused then, the rest still
    /// pass.
    #[serde(skip)]
    pub interceptor: Option<std::sync::Arc<crate::mitm::Interceptor>>,

    /// Deprecated, with `context-window-scaling`: the window Claude Code
    /// believes routed models have, which scaled routes report usage
    /// against. Normally absent, so the service reads Claude Code's own
    /// setting at startup ([`Config::adopt_client_window`]); an explicit
    /// value was the escape hatch for a settings file the service cannot see.
    pub declared_context_window: Option<u64>,
    /// Set when [`Self::declared_context_window`] came from the client
    /// rather than the config file, so doctor doesn't flag it as deprecated.
    #[serde(skip)]
    pub declared_adopted: bool,
    /// What sizes routed models when no declaration is in force, as the
    /// service can tell ([`Config::adopt_client_window`]): the 1M opt-out,
    /// but never a Claude Code version, so doctor scales as the service does.
    #[serde(skip)]
    pub undeclared_window: Undeclared,

    /// Routes the router generates rather than reads: the built-in Grok,
    /// Muse and Gemini families when enabled, one per `[[openai-providers]]`
    /// model entry, and the `-fast` twins of `models`. Rebuilt by
    /// [`Config::prepare`], never read from TOML.
    ///
    /// Kept apart from `models` so a deprecated `[[models]]` block, which
    /// replaces that list wholesale, cannot take a generated route with it.
    #[serde(skip)]
    pub generated_models: Vec<ModelRoute>,

    /// Routes the router serves that no install is expected to set up: the
    /// `-ultrafast` twins of `models` (managed mode only; their tier reaches
    /// Codex through the managed child's config), which only some plans may
    /// use. Kept out of [`Self::effective_models`], which setup, doctor and
    /// the settings checks walk, so they ask nothing of a person who never
    /// adds them; [`Self::route`] finds them. Rebuilt with
    /// `generated_models`.
    #[serde(skip)]
    pub opt_in_models: Vec<ModelRoute>,

    /// The account's Codex catalog ([`crate::codex_catalog::Catalog`]):
    /// a subscription's refuses an `-ultrafast` twin's turn when the plan
    /// lacks the tier, and either sign-in's gives `[gpt] daybreak = true`
    /// each model's Daybreak program. Set by `serve` where there is a
    /// catalog to ask ([`crate::codex_catalog::Source::of`]); `None` forwards
    /// every twin turn and selects no Daybreak program.
    #[serde(skip)]
    pub codex_catalog: Option<std::sync::Arc<crate::codex_catalog::Catalog>>,

    #[serde(skip)]
    pub native_search: NativeSearchLimits,

    /// The managed child's auth dir ([`Self::managed_auth_dir`]), whose
    /// logins the proxy inspects before forwarding a request that relies on
    /// them: the Muse gate ([`crate::muse::refusal`]) and the exclusion
    /// check ([`crate::exclusions`]). Set by `serve`; `None` refuses every
    /// Muse request and checks no exclusion (an external child's logins are
    /// its own).
    #[serde(skip)]
    pub auth_dir: Option<PathBuf>,
}

/// The optional Grok family. `enabled` gates the built-in routes, the
/// doctor auth/model checks, and `login grok`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct GrokConfig {
    #[serde(default)]
    pub enabled: bool,

    /// Deprecated: rescale the built-in Grok routes' reported usage. See
    /// [`ModelRoute::context_window_scaling`].
    #[serde(default)]
    pub context_window_scaling: bool,
}

/// `[gpt]`: the credential behind the built-in GPT routes.
// No `Debug` outside tests: `api_key` must not reach a log through `{:?}`.
#[derive(Clone, Default, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(Debug))]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct GptConfig {
    #[serde(default)]
    pub auth: GptAuth,

    /// Loaded from `[gpt] api-key` in the sibling `secrets.toml`, never from
    /// the config file, and only under `auth = "api-key"`. `None` there means
    /// the key is missing: the GPT routes have no credential, and doctor says
    /// so.
    #[serde(skip)]
    pub api_key: Option<String>,

    /// `OpenAI` Daybreak, after Codex's setting ([`crate::cyber_access`]):
    /// `true`, each GPT route's requests select the Daybreak program the
    /// account's Codex catalog lists for its model (the Codex logins', or
    /// the API key's); `false`, they select `standard`; unset, they select
    /// nothing and `OpenAI` decides. The managed child only; a route's own
    /// `cyber-access` wins.
    pub daybreak: Option<bool>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum GptAuth {
    /// The Codex OAuth login (`model-router login`), billed to the `ChatGPT`
    /// subscription.
    #[default]
    Subscription,
    /// An `OpenAI` API key, billed per token, served through the managed
    /// child's Codex executor (the Responses API).
    ApiKey,
}

/// The optional Muse family. `enabled` gates the built-in routes, the
/// doctor auth check, and `login muse`; `contributor` opts in to Muse
/// Code's Contributor mode ([`MuseMode`]).
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct MuseConfig {
    #[serde(default)]
    pub enabled: bool,

    /// Contributor mode, which Meta trains on. Off by default, and inert
    /// while `enabled` is off.
    #[serde(default)]
    pub contributor: bool,
}

impl MuseConfig {
    #[must_use]
    pub const fn mode(&self) -> MuseMode {
        match (self.enabled, self.contributor) {
            (false, _) => MuseMode::Off,
            (true, false) => MuseMode::Standard,
            (true, true) => MuseMode::Contributor,
        }
    }
}

/// How the router talks to Meta, mirroring Muse Code 1.4.9 (measured against
/// a loopback mock): Standard mode sends the plain model ID and no
/// [`crate::muse::CONTRIBUTOR_HEADER`]; Contributor mode the `-contributor`
/// ID and that header set to `1`. [`crate::muse`] says how each is kept.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MuseMode {
    /// `[muse]` is off: the child serves no Meta model at all.
    #[default]
    Off,
    Standard,
    Contributor,
}

impl MuseMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Standard => "Standard",
            Self::Contributor => "Contributor",
        }
    }
}

/// The optional Gemini family, on an AI Studio API key. `enabled` gates the
/// built-in routes, the key entry in the managed child's config and the
/// doctor check.
#[derive(Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct GeminiConfig {
    #[serde(default)]
    pub enabled: bool,

    /// The user's consent to Hydrogen running on Google's free tier, where
    /// Google may use their prompts to improve its products. Off, a
    /// Hydrogen request goes out only once the key's project is shown to
    /// have billing ([`crate::gemini_billing`]).
    #[serde(default)]
    pub allow_free_tier: bool,

    /// Loaded from `[gemini] api-key` in the sibling `secrets.toml`, never
    /// from the config file, and only while `enabled`. `None` there means
    /// the key is missing: the Gemini routes have no credential, and doctor
    /// says so.
    #[serde(skip)]
    pub api_key: Option<String>,
}

// By hand, so the key never reaches a log or a test failure through `{:?}`.
impl std::fmt::Debug for GeminiConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GeminiConfig")
            .field("enabled", &self.enabled)
            .field("allow_free_tier", &self.allow_free_tier)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct WebSearchConfig {
    #[serde(default)]
    pub mode: WebSearchMode,
}

/// How the router answers Claude Code's `WebSearch` sub-call for GPT and
/// open-weights agents. A Grok, Muse or Gemini agent's search always goes to
/// its own vendor's search, whatever the mode.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum WebSearchMode {
    /// Answer from the Codex search backend (`/v1/alpha/search`), falling
    /// back to `scrape` when that call fails.
    #[default]
    Alpha,
    /// Forward to the LLM upstream as-is, then scrape links from the response
    /// text into empty `web_search_tool_result` blocks.
    Scrape,
    /// Pass GPT, open-weights and Claude `WebSearch` sub-calls through
    /// untouched.
    Off,
}

/// `[auto-mode-classifier]`: the router judges the tool calls of routed
/// (non-Claude) replies for Claude Code's auto mode and returns
/// `safeguard_results`, instead of leaving the session to Claude Code's
/// billed local classifier. Off by default; with `enabled = false` the
/// router behaves exactly as it does without the section.
#[serde_inline_default]
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct AutoModeClassifierConfig {
    #[serde(default)]
    pub enabled: bool,

    /// The judge, whose verdict is final: the routing ID of a configured
    /// non-Claude route, or a model the `cliproxy` upstream serves directly
    /// (such as `codex-auto-review`), which is sent as Codex models are.
    #[serde_inline_default(AUTO_MODE_DEFAULT_MODEL.to_string())]
    pub model: String,

    /// Reasoning effort for the judge's call.
    // `Option::from`, not `Some`: pedantic clippy flags a default fn that
    // always returns `Some` (`unnecessary_wraps`), and the one this
    // generates takes no `allow`.
    #[serde_inline_default(Option::from(AUTO_MODE_DEFAULT_EFFORT.to_string()))]
    pub effort: Option<String>,

    /// The upstream's `service_tier` for the judge's call (`"priority"` on
    /// Codex: faster, at more usage); unset sends none.
    pub service_tier: Option<String>,

    /// The screen, named as `model` is: each call is classified on it
    /// first, its allow is final, and anything else goes on to the judge.
    /// Empty, the judge classifies every call ([`Self::screen`]).
    #[serde_inline_default(Option::from(AUTO_MODE_DEFAULT_SCREEN_MODEL.to_string()))]
    pub screen_model: Option<String>,

    /// Reasoning effort for the screen's call (never the judge's `effort`).
    #[serde_inline_default(Option::from(AUTO_MODE_DEFAULT_EFFORT.to_string()))]
    pub screen_effort: Option<String>,

    /// `service_tier` for the screen's call (never the judge's).
    pub screen_service_tier: Option<String>,

    /// Where Claude Code's default auto-mode policy comes from. Never read
    /// from TOML: `serve` points it at the installed Claude Code versions,
    /// tests at a fake.
    #[serde(skip)]
    pub defaults: crate::auto_mode::DefaultsSource,

    #[serde(skip)]
    pub limits: AutoModeLimits,
}

/// Bounds on judging replies. Public only so tests can shrink these;
/// production always uses [`Default`].
#[derive(Clone, Copy, Debug)]
pub struct AutoModeLimits {
    /// Each call's classification budget, queueing and both stages
    /// included, counted from when its input finished streaming.
    pub reply_budget: std::time::Duration,
    /// How often a held stream gets an SSE ping (Claude Code's own idle
    /// timeout is 180 s).
    pub ping_interval: std::time::Duration,
    /// Classifier calls in flight at once, across every reply and both
    /// stages.
    pub max_concurrent: usize,
}

impl Default for AutoModeLimits {
    fn default() -> Self {
        Self {
            reply_budget: std::time::Duration::from_secs(90),
            ping_interval: std::time::Duration::from_secs(10),
            max_concurrent: 8,
        }
    }
}

/// The classifier model `[auto-mode-classifier]` uses unless told otherwise.
pub const AUTO_MODE_DEFAULT_MODEL: &str = "gpt-6.1-sol";
/// The default screen: fast, and on the benchmark it almost never allowed
/// a call Claude Code's own classifier blocks.
pub const AUTO_MODE_DEFAULT_SCREEN_MODEL: &str = "gpt-6-luna";
/// Both stages' default effort.
pub const AUTO_MODE_DEFAULT_EFFORT: &str = "low";

impl Default for AutoModeClassifierConfig {
    fn default() -> Self {
        toml::from_str("").expect("every AutoModeClassifierConfig field must have a serde default")
    }
}

impl AutoModeClassifierConfig {
    /// The screen's model, or `None` when `screen-model` is empty.
    #[must_use]
    pub fn screen(&self) -> Option<&str> {
        self.screen_model
            .as_deref()
            .filter(|model| !model.is_empty())
    }
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(Debug))]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct OpenAiProvider {
    pub name: String,
    pub base_url: String,
    pub models: Vec<ProviderModel>,

    /// Loaded from the sibling `secrets.toml`, never from the config file
    /// (`deny_unknown_fields` rejects an inline `api-key`). `None` means the
    /// provider is configured but keyless: it is skipped in the generated
    /// child config and flagged by doctor and `verify-providers`.
    #[serde(skip)]
    pub api_key: Option<String>,
}

/// `secrets.toml`, sibling of the config file: keeps API keys out of the
/// freely-editable config. `[openai-providers]` maps provider name to key;
/// `[gpt] api-key` is the `OpenAI` key for `[gpt] auth = "api-key"`, and
/// `[gemini] api-key` the AI Studio key for `[gemini] enabled = true`.
#[derive(Default, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct SecretsFile {
    #[serde(default)]
    openai_providers: BTreeMap<String, String>,
    #[serde(default)]
    gpt: KeySecret,
    #[serde(default)]
    gemini: KeySecret,
}

/// A secrets section holding one API key.
#[derive(Default, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct KeySecret {
    api_key: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct ProviderModel {
    /// Exact model ID on the provider (e.g. `accounts/fireworks/models/...`).
    pub name: String,
    /// The model ID Claude Code requests (becomes a routed model).
    pub routing_id: String,
    pub display_name: String,

    /// The model's real context window in tokens. Discovered from the host at
    /// startup ([`crate::discovery`]); set it only to override a host whose
    /// catalog reports nothing useful.
    pub context_window: Option<u64>,

    /// Deprecated; see [`ModelRoute::context_window_scaling`].
    #[serde(default)]
    pub context_window_scaling: bool,

    /// `OpenRouter` only: route this model solely to sub-providers whose
    /// window is at least this many tokens. The service picks them from the
    /// host's endpoint list at start ([`crate::discovery`]) and pins them
    /// per request through the child config; a model that asks for this and
    /// has no applicable selection is not served at all rather than served
    /// unpinned. Independent of `context-window`, which stays the route's
    /// window claim.
    pub min_context_window: Option<u64>,

    /// The sub-provider slugs the service pinned for this model, from the
    /// last successful lookup for at least [`Self::min_context_window`].
    /// Filled by [`crate::discovery::apply_cached_windows`]; never read from
    /// TOML. `None` with `min_context_window` set means: not served.
    #[serde(skip)]
    pub pinned_providers: Option<Vec<String>>,

    /// The most output tokens the host accepts for this model: a request's
    /// larger `max_tokens` is lowered to it; a smaller or missing one is
    /// forwarded as sent.
    pub max_output_tokens: Option<u64>,
}

impl ProviderModel {
    /// Whether this model may be served: everything but a model that asked
    /// for sub-provider pinning and has no applicable selection.
    #[must_use]
    pub fn is_served(&self) -> bool {
        self.min_context_window.is_none() || self.pinned_providers.is_some()
    }
}

/// Whether `base_url` is `OpenRouter`, the one host with sub-provider routing
/// and the only one whose requests may carry a `provider` preference. Exact
/// host match on the parsed URL: a lookalike such as
/// `openrouter.ai.example.com` is another host.
#[must_use]
pub fn is_openrouter(base_url: &str) -> bool {
    reqwest::Url::parse(base_url).is_ok_and(|url| url.host_str() == Some("openrouter.ai"))
}

/// See [`Config::provider_model`]. The child trims an effort suffix before
/// it looks the alias up, so a suffixed alias reaches the same model.
fn provider_model<'a>(
    providers: &'a [OpenAiProvider],
    upstream_model: &str,
) -> Option<&'a ProviderModel> {
    let routing_id = split_effort_suffix(upstream_model.trim())
        .0
        .trim()
        .strip_prefix(DERIVED_ALIAS_PREFIX)?;
    providers
        .iter()
        .flat_map(|provider| &provider.models)
        .find(|model| model.routing_id == routing_id)
}

/// The internal `CLIProxyAPI` alias for a provider model. Routing IDs are
/// globally unique and charset-restricted (validation), so prefixing alone is
/// injective; the provider name would add nothing but ambiguity.
#[must_use]
pub fn derived_alias(routing_id: &str) -> String {
    format!("{DERIVED_ALIAS_PREFIX}{routing_id}")
}

#[serde_inline_default]
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct ModelRoute {
    pub routing_id: String,

    #[serde_inline_default(CLIPROXY_UPSTREAM.to_string())]
    pub upstream: String,

    pub upstream_model: String,
    pub display_name: String,

    /// Which vendor family serves this route. Read from TOML (defaulting to
    /// `gpt`) so a hand-written entry pointing at a Grok or Muse upstream
    /// gets the right effort suffix, overflow dialect and search backend;
    /// every generated route sets it explicitly.
    #[serde(default)]
    pub family: ModelFamily,

    /// The model's real context window in tokens. See [`ProviderModel`].
    pub context_window: Option<u64>,

    /// Deprecated in favour of a per-model `autoCompactWindow`, and kept so
    /// existing installs behave as they did: rescale this route's reported
    /// usage so Claude Code compacts at the model's real window rather than
    /// at the single one it believes every routed model has. Only a window
    /// *larger* than the declared one is scaled — see [`UsageScale`].
    #[serde(default)]
    pub context_window_scaling: bool,

    /// Computed by [`Config::prepare`] from the two fields above and the
    /// client-side window; never read from TOML.
    #[serde(skip)]
    pub usage_scale: Option<UsageScale>,

    /// See [`ProviderModel::min_context_window`]; generated routes only.
    #[serde(skip)]
    pub min_context_window: Option<u64>,

    /// See [`ProviderModel::pinned_providers`]; generated routes only.
    #[serde(skip)]
    pub pinned_providers: Option<Vec<String>>,

    /// See [`ProviderModel::max_output_tokens`]; generated routes only.
    #[serde(skip)]
    pub max_output_tokens: Option<u64>,

    /// The service tier the route asks for ([`crate::service_tier`]):
    /// `Standard` but on the generated `-fast` and `-ultrafast` twins; never
    /// read from TOML.
    #[serde(skip)]
    pub tier: crate::service_tier::ServiceTier,

    /// The `access_programs.cyber` value this route's turns select
    /// ([`crate::cyber_access`]): GPT routes on the managed child only.
    /// `None` names none; `[gpt] daybreak` may still pick one per turn.
    pub cyber_access: Option<CyberAccess>,
}

impl ModelRoute {
    /// [`split_effort_suffix`] of this route's `upstream_model`.
    #[must_use]
    pub fn split_upstream_model(&self) -> (&str, Option<&str>) {
        split_effort_suffix(&self.upstream_model)
    }

    /// The scale this route's reported usage needs, if any: `None` when
    /// scaling is off, the real window is unknown, or it is not larger than
    /// the client's (an identity scale is a no-op, and scaling up is unsound).
    fn scale_for(&self, declared: Option<u64>, undeclared: Undeclared) -> Option<UsageScale> {
        let actual = self
            .context_window
            .filter(|_| self.context_window_scaling)?;
        let client = client_context_window(declared, undeclared);
        if actual <= client {
            return None;
        }
        UsageScale::new(client, actual)
    }

    /// The window this route asked its sub-providers for when the service
    /// has no applicable selection, so the route is not served at all
    /// (see [`ProviderModel::min_context_window`]).
    #[must_use]
    pub fn unserved_min_window(&self) -> Option<u64> {
        self.min_context_window
            .filter(|_| self.pinned_providers.is_none())
    }
}

/// One `[[model-overrides]]` entry: the [`ModelRoute`] fields it sets, the
/// rest left as the route it overrides has them.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct ModelOverride {
    routing_id: String,
    upstream: Option<String>,
    upstream_model: Option<String>,
    display_name: Option<String>,
    family: Option<ModelFamily>,
    context_window: Option<u64>,
    context_window_scaling: Option<bool>,
    cyber_access: Option<CyberAccess>,
}

impl ModelOverride {
    /// Sets the fields this entry names on `route`.
    fn apply(self, route: &mut ModelRoute) {
        let Self {
            routing_id: _,
            upstream,
            upstream_model,
            display_name,
            family,
            context_window,
            context_window_scaling,
            cyber_access,
        } = self;
        if let Some(upstream) = upstream {
            route.upstream = upstream;
        }
        if let Some(upstream_model) = upstream_model {
            route.upstream_model = upstream_model;
        }
        if let Some(display_name) = display_name {
            route.display_name = display_name;
        }
        if let Some(family) = family {
            route.family = family;
        }
        if context_window.is_some() {
            route.context_window = context_window;
        }
        if let Some(scaling) = context_window_scaling {
            route.context_window_scaling = scaling;
        }
        if cyber_access.is_some() {
            route.cyber_access = cyber_access;
        }
    }

    /// A route of its own, for an entry naming no existing route.
    fn into_route(self) -> anyhow::Result<ModelRoute> {
        ensure!(
            self.upstream_model.is_some() && self.display_name.is_some(),
            "[[model-overrides]] entry {:?} names no built-in route, so it adds one and needs \
             upstream-model and display-name",
            self.routing_id
        );
        let mut route = ModelRoute {
            routing_id: self.routing_id.clone(),
            upstream: CLIPROXY_UPSTREAM.to_string(),
            ..ModelRoute::default()
        };
        self.apply(&mut route);
        Ok(route)
    }
}

// No `Debug` outside tests: `api_key` must not reach a log through `{:?}`.
#[serde_inline_default]
#[derive(Clone, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(Debug))]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct UpstreamConfig {
    #[serde(default)]
    pub mode: UpstreamMode,

    /// Managed mode's loopback child port.
    #[serde_inline_default(8317)]
    pub port: u16,

    /// External mode's loopback base URL.
    pub base_url: Option<String>,

    /// External mode's optional gateway credential.
    pub api_key: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum UpstreamMode {
    #[default]
    Managed,
    /// A `CLIProxyAPI` the router doesn't run, at a loopback `base-url`.
    /// For tests and experiments that stand in for the child (the
    /// auto-mode classifier's harness does); not offered to users.
    External,
    Stub,
}

impl UpstreamMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Managed => "managed",
            Self::External => "external",
            Self::Stub => "stub",
        }
    }
}

#[serde_inline_default]
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct CaptureConfig {
    #[serde(default)]
    pub enabled: bool,

    #[serde_inline_default(PathBuf::from("model-router-capture.jsonl"))]
    pub file: PathBuf,

    /// Maximum response-body bytes retained in each capture record.
    #[serde_inline_default(10 * 1024 * 1024)]
    pub max_response_body_bytes: usize,
}

impl Default for Config {
    fn default() -> Self {
        toml::from_str("").expect("every Config field must have a serde default")
    }
}

impl Default for CaptureConfig {
    fn default() -> Self {
        toml::from_str("").expect("every CaptureConfig field must have a serde default")
    }
}

impl Default for UpstreamConfig {
    fn default() -> Self {
        toml::from_str("").expect("every UpstreamConfig field must have a serde default")
    }
}

fn default_upstreams() -> BTreeMap<String, UpstreamConfig> {
    BTreeMap::from([(CLIPROXY_UPSTREAM.to_string(), UpstreamConfig::default())])
}

/// Renders the commented `[[model-overrides]]` template section, with the
/// built-in route list generated from the actual defaults so the template can
/// never drift from `default_models()`.
fn template_models_section(models: &[ModelRoute]) -> String {
    let routes = models
        .iter()
        .map(|route| {
            let window = route
                .context_window
                .map_or_default(|window| format!(", {window} tokens"));
            format!("#   {} ({}{window})", route.routing_id, route.display_name)
        })
        .collect::<Vec<_>>()
        .join("\n");
    let (example, example_name) = models
        .first()
        .map_or(("gpt-6.1-sol", "GPT-6.1 Sol"), |route| {
            (route.routing_id.as_str(), route.display_name.as_str())
        });
    format!(
        "# Built-in GPT routes, always served:\n{routes}\n# Each GPT route with a priority tier \
         also gets a <routing-id>-fast twin.\n# [[model-overrides]] entries merge onto the \
         built-in routes by routing-id:\n# one naming a built-in route changes only the fields \
         it sets, and one with a\n# new routing-id adds a route (upstream-model and \
         display-name required).\n# Fields: upstream-model, display-name, family (\"gpt\", \
         \"grok\", \"muse\", \"gemini\"),\n# context-window, cyber-access (described under \
         [gpt] below).\n#[[model-overrides]]\n#routing-id = \
         \"{example}\"\n#display-name = \"{example_name} (custom)\"\n#\n#[[model-overrides]]\n\
         #routing-id = \"my-route\"\n#upstream-model = \"some-model\"\n#display-name = \"My \
         Route\"\n"
    )
}

/// Renders the commented `[grok]` template section, with the built-in route
/// list generated from [`GROK_MODELS`] so the template can never drift from
/// what the code actually serves.
fn template_grok_section() -> String {
    let routes = template_route_lines(&GROK_MODELS, GROK_CONTEXT_WINDOW);
    format!(
        "# Optional Grok (xAI) family: rides the same managed CLIProxyAPI child\n# under an xAI \
         subscription OAuth login (`model-router login grok`).\n# Off by default. Built-in routes \
         when enabled:\n{routes}\n#[grok]\n# Default: false\n#enabled = true\n"
    )
}

/// One commented line per built-in route of a family, for its template
/// section.
fn template_route_lines(table: &[(&str, &str)], window: u64) -> String {
    table
        .iter()
        .map(|(model, _)| format!("#   {model} ({window} tokens)"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Renders the commented `[muse]` template section from [`MUSE_MODELS`], as
/// [`template_grok_section`] does for Grok.
fn template_muse_section() -> String {
    let routes = template_route_lines(&MUSE_MODELS, MUSE_CONTEXT_WINDOW);
    format!(
        "# Optional Muse (Meta) family: rides the same managed CLIProxyAPI child\n# under a Muse \
         Code subscription OAuth login (`model-router login muse`).\n# Off by default. Muse \
         Wonder Full needs the Power or Maximum plan.\n# Built-in routes when enabled:\n\
         {routes}\n#[muse]\n# Default: false\n#enabled = true\n# contributor = true opts in \
         to Contributor mode, which Meta trains on in\n# exchange for more usage: Muse routes \
         then use the -contributor model IDs\n# and carry Muse Code's Contributor header. \
         Default: false\n#contributor = true\n"
    )
}

/// Renders the commented `[gemini]` template section from [`GEMINI_MODELS`],
/// as [`template_grok_section`] does for Grok.
fn template_gemini_section() -> String {
    let routes = template_route_lines(&GEMINI_MODELS, GEMINI_CONTEXT_WINDOW);
    format!(
        "# Optional Gemini (Google) family: bills a Google AI Studio API key per token.\n# Off \
         by default. `model-router set-key gemini` puts the key in secrets.toml.\n# Built-in \
         routes when enabled:\n{routes}\n#[gemini]\n# Default: false\n#enabled = true\n# \
         Google also serves gemini-4-hydrogen to a project without billing, on a\n# free tier \
         where, outside the EEA, Switzerland and the UK, it may use your\n# prompts to improve \
         its products. Unless allow-free-tier is\n# \
         set, the router first checks once per run that the\n# key's project has billing (a \
         short request to a paid-only model, about\n# $0.0005) and refuses Hydrogen \
         otherwise.\n# Default: false\n#allow-free-tier = true\n"
    )
}

/// The fully static provider / context-window section of the config
/// template. Kept out of the interpolated body so `template` stays readable.
const TEMPLATE_PROVIDERS_SECTION: &str = r#"# OpenAI-compatible providers (managed mode only): the managed CLIProxyAPI
# child gains these as `openai-compatibility` upstreams, and each model entry
# below becomes a routed model automatically — no [[model-overrides]] entry
# needed.
# `name` is the provider's exact model ID; `routing-id` is what Claude Code
# requests. API keys do NOT go in this file: put them in secrets.toml next
# to it (chmod 600), keyed by provider name:
#   [openai-providers]
#   openrouter = "sk-or-..."
#[[openai-providers]]
#name = "openrouter"
#base-url = "https://openrouter.ai/api/v1"
#
#[[openai-providers.models]]
#name = "moonshotai/kimi-k3"
#routing-id = "kimi-k3"
#display-name = "Kimi K3"
# The model's real context window is discovered from the host at startup
# (cached in the state dir); `doctor` checks it against where Claude Code
# compacts the route. Override it for hosts whose catalog reports none.
#context-window = 1048576
# OpenRouter only: route this model solely to sub-providers serving at least
# this many tokens (OpenRouter otherwise routes to any of them, and their
# windows differ). The service picks and pins them at start; `verify-providers`
# shows which. A model with no qualifying sub-provider is not served.
#min-context-window = 1000000
# The most output tokens the host accepts for this model. Claude Code asks
# for 32000, and 128000 to continue a cut reply; a host with a lower limit
# refuses those requests. Set this to the host's limit and larger requests
# are lowered to it. Unset: the request's own value is forwarded.
#max-output-tokens = 8192

"#;

impl Config {
    /// Loads a TOML config, or returns defaults when the path does not exist.
    ///
    /// # Errors
    /// Returns an error for unreadable, invalid, or unsafe configuration.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let mut config = if path.exists() {
            let contents = std::fs::read_to_string(path)
                .with_context(|| format!("failed to read config {}", path.display()))?;
            parse_toml_sanitized(&contents, path)?
        } else {
            tracing::info!(config_path = %path.display(), "Config file not found; using defaults");
            Self::default()
        };
        config.load_secrets(&path.with_file_name("secrets.toml"))?;
        config.prepare()?;
        Ok(config)
    }

    /// Attaches API keys from `secrets.toml` to matching providers, the GPT
    /// key under `[gpt] auth = "api-key"`, and the Gemini key under
    /// `[gemini] enabled = true`. A missing file or missing entry
    /// is not an error (the route runs degraded and doctor/verify-providers
    /// point at it); an unreadable or invalid file is.
    ///
    /// # Errors
    /// Returns an error when the secrets file exists but cannot be read or
    /// parsed.
    pub fn load_secrets(&mut self, path: &Path) -> anyhow::Result<()> {
        let gpt_key = self.gpt.auth == GptAuth::ApiKey;
        let wanted = !self.openai_providers.is_empty() || gpt_key || self.gemini.enabled;
        if !wanted || !path.exists() {
            return Ok(());
        }
        let contents = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read secrets {}", path.display()))?;
        let secrets: SecretsFile = parse_toml_sanitized(&contents, path)?;
        for name in secrets.openai_providers.keys() {
            if !self.openai_providers.iter().any(|p| &p.name == name) {
                tracing::warn!(
                    "secrets.toml names openai-provider {name:?} which is not in the config"
                );
            }
        }
        for provider in &mut self.openai_providers {
            provider.api_key = secrets.openai_providers.get(&provider.name).cloned();
        }
        if gpt_key {
            self.gpt.api_key = secrets.gpt.api_key;
        }
        if self.gemini.enabled {
            self.gemini.api_key = secrets.gemini.api_key;
        }
        Ok(())
    }

    /// Normalizes legacy names, rebuilds derived routes, and validates.
    /// Idempotent; every construction path (load, tests, embedding) must call
    /// this before the config is used for routing.
    ///
    /// # Errors
    /// Returns an error when any safety or consistency invariant is violated.
    pub fn prepare(&mut self) -> anyhow::Result<()> {
        self.resolve_models()?;
        self.normalize_legacy_upstream_name()?;
        self.rebuild_generated_models();
        self.validate()?;
        self.compute_usage_scales();
        Ok(())
    }

    /// Whether the config file itself sets the deprecated
    /// `declared-context-window` (rather than it being adopted).
    pub(crate) const fn declares_window_in_config(&self) -> bool {
        self.declared_context_window.is_some() && !self.declared_adopted
    }

    /// Takes the context window Claude Code was configured with (`client`,
    /// from its environment or settings) as `declared-context-window` unless
    /// the config states one, and rescales the routes for it. With neither,
    /// they are scaled for Claude Code's own default as of the newest version
    /// (the service runs under none), or 200K when `opted_out_of_1m`. An
    /// explicit value wins: it is the escape hatch for a project-level
    /// settings override, which a service started outside the project cannot
    /// see.
    pub(crate) fn adopt_client_window(&mut self, client: EnvSetting, opted_out_of_1m: bool) {
        if self.declared_context_window.is_none() {
            self.declared_context_window = client.value();
            self.declared_adopted = self.declared_context_window.is_some();
        }
        self.undeclared_window = Undeclared {
            version: None,
            opted_out: opted_out_of_1m,
        };
        self.compute_usage_scales();
    }

    /// [`Self::adopt_client_window`] with the value in force for a client
    /// started in `project` (the process environment, else the settings
    /// files).
    pub fn read_client_window(&mut self, home: Option<&Path>, project: &Path) {
        let settings = crate::claude_settings::settings_by_precedence(home, project);
        let env = crate::client_window::WindowEnv::read();
        self.adopt_client_window(
            crate::client_window::resolve(&env, &settings),
            crate::client_window::undeclared(&env, &settings).opted_out,
        );
    }

    /// Resolves every route's usage scale.
    fn compute_usage_scales(&mut self) {
        let (declared, undeclared) = (self.declared_context_window, self.undeclared_window);
        for route in self
            .models
            .iter_mut()
            .chain(self.generated_models.iter_mut())
            .chain(self.opt_in_models.iter_mut())
        {
            route.usage_scale = route.scale_for(declared, undeclared);
        }
    }

    /// Logs every route that asks for `context-window-scaling` and runs
    /// unscaled. Never an error: a declaration raised to a route's window or
    /// past it (setup's 1M) with the key left behind must still serve.
    pub fn warn_unscaled_routes(&self) {
        let client = client_context_window(self.declared_context_window, self.undeclared_window);
        for route in self
            .effective_models()
            .filter(|route| route.context_window_scaling && route.usage_scale.is_none())
        {
            if let Some(window) = route.context_window {
                tracing::warn!(
                    route = route.routing_id,
                    window,
                    client,
                    "context-window-scaling is set but the real window is not larger than the \
                     one Claude Code believes; leaving this route unscaled"
                );
            } else {
                tracing::warn!(
                    route = route.routing_id,
                    "context-window-scaling is set but no context window is known; this route \
                     will not be scaled (set `context-window` explicitly to scale it anyway)"
                );
            }
        }
    }

    /// The managed child's auth dir, or `None` when the `cliproxy` upstream
    /// is not managed: the one place that decides whose Meta logins may
    /// vouch for Muse requests ([`crate::muse::refusal`]), for `serve` and
    /// `doctor` alike.
    #[must_use]
    pub fn managed_auth_dir(&self, dirs: &crate::state::Dirs) -> Option<PathBuf> {
        self.is_managed().then(|| dirs.auth_dir())
    }

    /// Whether the `cliproxy` upstream is a child the router manages.
    #[must_use]
    pub fn is_managed(&self) -> bool {
        self.upstreams
            .get(CLIPROXY_UPSTREAM)
            .is_some_and(|upstream| upstream.mode == UpstreamMode::Managed)
    }

    /// The `cliproxy` upstream (present in every prepared config).
    ///
    /// # Panics
    /// Panics when called on a config that failed or skipped [`Self::prepare`].
    #[must_use]
    pub fn cliproxy_upstream(&self) -> &UpstreamConfig {
        self.upstreams
            .get(CLIPROXY_UPSTREAM)
            .expect("prepared config always contains the cliproxy upstream")
    }

    /// Every route the router serves: [`Self::models`] plus the
    /// generated ones (built-in Grok, Muse and Gemini, `[[openai-providers]]`,
    /// the `-fast` twins).
    pub fn effective_models(&self) -> impl Iterator<Item = &ModelRoute> {
        self.models.iter().chain(self.generated_models.iter())
    }

    /// The `[[openai-providers.models]]` entry a route's upstream model
    /// reaches through its `CLIProxyAPI` alias, effort suffix or not.
    #[must_use]
    pub fn provider_model(&self, upstream_model: &str) -> Option<&ProviderModel> {
        provider_model(&self.openai_providers, upstream_model)
    }

    /// The route clients address as `routing_id`, if any.
    #[must_use]
    pub fn route(&self, routing_id: &str) -> Option<&ModelRoute> {
        self.effective_models()
            .chain(&self.opt_in_models)
            .find(|route| route.routing_id == routing_id)
    }

    /// Builds [`Self::models`]: the deprecated `[[models]]` block in place
    /// of the built-in routes when there is one, then `[[model-overrides]]`
    /// merged on by routing-id. Consumes both inputs, so a second
    /// [`Self::prepare`] leaves the result (and any route added since) as is.
    fn resolve_models(&mut self) -> anyhow::Result<()> {
        if let Some(legacy) = self.legacy_models.take() {
            tracing::warn!(
                "[[models]] is deprecated: it replaces the built-in routes wholesale, so routes \
                 added in later releases are missing; move its entries into [[model-overrides]] \
                 (one entry per routing-id, merged with any already there), which keeps the \
                 built-in routes and merges entries onto them by routing-id"
            );
            self.models = legacy;
            self.legacy_models_block = true;
        }
        let mut seen = HashSet::new();
        for entry in std::mem::take(&mut self.model_overrides) {
            ensure!(
                seen.insert(entry.routing_id.clone()),
                "duplicate [[model-overrides]] routing-id: {}",
                entry.routing_id
            );
            match self
                .models
                .iter_mut()
                .find(|route| route.routing_id == entry.routing_id)
            {
                Some(route) => entry.apply(route),
                None => self.models.push(entry.into_route()?),
            }
        }
        Ok(())
    }

    fn normalize_legacy_upstream_name(&mut self) -> anyhow::Result<()> {
        if let Some(legacy) = self.upstreams.remove(LEGACY_UPSTREAM) {
            ensure!(
                !self.upstreams.contains_key(CLIPROXY_UPSTREAM),
                "config defines both [upstreams.{LEGACY_UPSTREAM}] and \
                 [upstreams.{CLIPROXY_UPSTREAM}]; keep only `{CLIPROXY_UPSTREAM}`"
            );
            tracing::warn!(
                "[upstreams.{LEGACY_UPSTREAM}] is deprecated; rename it to \
                 [upstreams.{CLIPROXY_UPSTREAM}]"
            );
            self.upstreams.insert(CLIPROXY_UPSTREAM.to_string(), legacy);
        }
        let mut warned = false;
        for route in &mut self.models {
            if route.upstream == LEGACY_UPSTREAM {
                if !warned {
                    tracing::warn!(
                        "model routes with upstream = \"{LEGACY_UPSTREAM}\" are deprecated; \
                         rename to \"{CLIPROXY_UPSTREAM}\""
                    );
                    warned = true;
                }
                route.upstream = CLIPROXY_UPSTREAM.to_string();
            }
        }
        Ok(())
    }

    /// Rebuilds every generated route. The Grok, Muse and Gemini families
    /// contribute nothing when disabled, so a config that never opts in is
    /// unchanged.
    /// The `-fast` twins come last, so any other route can claim their IDs.
    fn rebuild_generated_models(&mut self) {
        let derived = self.openai_providers.iter().flat_map(|provider| {
            provider.models.iter().map(|model| ModelRoute {
                routing_id: model.routing_id.clone(),
                upstream: CLIPROXY_UPSTREAM.to_string(),
                upstream_model: derived_alias(&model.routing_id),
                display_name: model.display_name.clone(),
                family: ModelFamily::OpenAiCompat,
                context_window: model.context_window,
                context_window_scaling: model.context_window_scaling,
                min_context_window: model.min_context_window,
                pinned_providers: model.pinned_providers.clone(),
                max_output_tokens: model.max_output_tokens,
                ..ModelRoute::default()
            })
        });
        let grok = if self.grok.enabled {
            built_in_routes(
                &GROK_MODELS,
                ModelFamily::Grok,
                GROK_CONTEXT_WINDOW,
                self.grok.context_window_scaling,
            )
        } else {
            Vec::new()
        };
        let muse_routes =
            || built_in_routes(&MUSE_MODELS, ModelFamily::Muse, MUSE_CONTEXT_WINDOW, false);
        let muse = match self.muse.mode() {
            MuseMode::Off => Vec::new(),
            MuseMode::Standard => muse_routes(),
            // Same routing IDs as Standard mode, so agents and settings keep
            // resolving across the switch.
            MuseMode::Contributor => {
                let mut routes = muse_routes();
                for route in &mut routes {
                    route.upstream_model.push_str(MUSE_CONTRIBUTOR_SUFFIX);
                }
                routes
            }
        };
        let gemini = if self.gemini.enabled {
            built_in_routes(
                &GEMINI_MODELS,
                ModelFamily::Gemini,
                GEMINI_CONTEXT_WINDOW,
                false,
            )
        } else {
            Vec::new()
        };
        let mut generated: Vec<ModelRoute> = grok
            .into_iter()
            .chain(muse)
            .chain(gemini)
            .chain(derived)
            .collect();
        // A route the user wrote or another generated route under a twin's ID wins.
        let taken = |generated: &[ModelRoute], twin: &ModelRoute| {
            self.models
                .iter()
                .chain(generated)
                .any(|route| route.routing_id == twin.routing_id)
        };
        for twin in FAST.of(&self.models) {
            if !taken(&generated, &twin) {
                generated.push(twin);
            }
        }
        let mut opt_in = RETIRED_FAST.of(&self.models);
        if self.is_managed() {
            opt_in.extend(ULTRAFAST.of(&self.models));
            opt_in.extend(RETIRED_ULTRAFAST.of(&self.models));
        }
        self.opt_in_models = opt_in
            .into_iter()
            .filter(|twin| !taken(&generated, twin))
            .collect();
        // A route written by hand to an open-weights model's alias reaches
        // the same host, so it keeps that model's output limit.
        for route in &mut self.models {
            if route.max_output_tokens.is_none()
                && let Some(model) = provider_model(&self.openai_providers, &route.upstream_model)
            {
                route.max_output_tokens = model.max_output_tokens;
            }
        }
        self.generated_models = generated;
    }

    /// Validates loopback binding, upstream URLs, and routing entries.
    ///
    /// # Errors
    /// Returns an error when any safety or consistency invariant is violated.
    pub fn validate(&self) -> anyhow::Result<()> {
        ensure!(
            self.bind_address.is_loopback(),
            "bind-address must be loopback; refusing to bind to {}",
            self.bind_address
        );
        validate_anthropic_base_url(&self.anthropic_upstream_base)?;
        ensure!(
            self.max_request_body_bytes > 0,
            "max-request-body-bytes must be greater than zero"
        );
        if let Some(token) = &self.ingress_token {
            ensure!(!token.is_empty(), "ingress-token cannot be empty");
            ensure!(
                token.bytes().all(|byte| is_slug_byte(byte) || byte == b'~'),
                "ingress-token may only contain URL-safe characters (alphanumeric, -, _, ., ~)"
            );
        }

        for name in self.upstreams.keys() {
            ensure!(
                name == CLIPROXY_UPSTREAM,
                "only the upstream name `{CLIPROXY_UPSTREAM}` is supported today; found {name:?}"
            );
        }
        let cliproxy = self.upstreams.get(CLIPROXY_UPSTREAM).ok_or_else(|| {
            anyhow::anyhow!(
                "upstreams must define `{CLIPROXY_UPSTREAM}`; only `{CLIPROXY_UPSTREAM}` is \
                 supported today"
            )
        })?;
        validate_cliproxy_upstream(cliproxy)?;

        ensure!(
            self.declared_context_window.is_none_or(|window| window > 0),
            "declared-context-window must be greater than zero"
        );

        let mut routing_ids = HashSet::new();
        for route in self.effective_models() {
            ensure!(
                !route.routing_id.is_empty(),
                "model routing-id cannot be empty"
            );
            ensure!(
                !route.upstream_model.is_empty(),
                "upstream-model cannot be empty for {}",
                route.routing_id
            );
            ensure!(
                !route.display_name.is_empty(),
                "display-name cannot be empty for {}",
                route.routing_id
            );
            ensure!(
                !route
                    .display_name
                    .bytes()
                    .any(|byte| byte.is_ascii_control()),
                "display-name contains control characters for {}",
                route.routing_id
            );
            ensure!(
                route.upstream == CLIPROXY_UPSTREAM,
                "model {} references upstream {:?}; only `{CLIPROXY_UPSTREAM}` is supported today",
                route.routing_id,
                route.upstream
            );
            ensure!(
                routing_ids.insert(&route.routing_id),
                "duplicate model routing-id: {}",
                route.routing_id
            );
            if let Some(window) = route.context_window {
                ensure!(
                    window > 0,
                    "context-window must be greater than zero for {}",
                    route.routing_id
                );
            }
            self.validate_muse_guards(route, cliproxy.mode)?;
            self.validate_gemini_route(route)?;
        }

        self.validate_gpt_auth(cliproxy)?;
        self.validate_cyber_access(cliproxy)?;
        self.validate_gemini(cliproxy)?;
        self.validate_openai_providers(cliproxy)?;
        self.validate_auto_mode_classifier()
    }

    /// An enabled classifier's models must each be a served route of a
    /// family other than Gemini or a model sent as Codex models are, and
    /// each effort and service tier one
    /// `CLIProxyAPI` knows, since a value it rejects fails every call.
    /// Nothing is checked while it is off, and the screen's settings only
    /// with a screen.
    fn validate_auto_mode_classifier(&self) -> anyhow::Result<()> {
        let section = &self.auto_mode_classifier;
        if !section.enabled {
            return Ok(());
        }
        self.validate_classifier_model("model", &section.model)?;
        validate_classifier_effort("effort", section.effort.as_deref())?;
        validate_classifier_service_tier("service-tier", section.service_tier.as_deref())?;
        if let Some(model) = section.screen() {
            self.validate_classifier_model("screen-model", model)?;
            validate_classifier_effort("screen-effort", section.screen_effort.as_deref())?;
            validate_classifier_service_tier(
                "screen-service-tier",
                section.screen_service_tier.as_deref(),
            )?;
        }
        Ok(())
    }

    /// A classifier model may be any route but a Gemini one, which nobody
    /// has measured as a classifier. (A Gemini session's calls are judged
    /// like any other, by the configured judge.)
    ///
    /// One that is not a route is sent to the `cliproxy` upstream as Codex
    /// models are, without any family's guards: so it must be one plain
    /// model ID, and never `auto` or a Grok, Muse or Gemini model, nor a
    /// Claude one (which would fail, or spend Claude quota through
    /// `CLIProxyAPI`).
    fn validate_classifier_model(&self, key: &str, model: &str) -> anyhow::Result<()> {
        if let Some(route) = self.route(model) {
            ensure!(
                route.family != ModelFamily::Gemini,
                "[auto-mode-classifier] {key} {model:?} is a Gemini route, and Gemini has not \
                 been evaluated as a classifier; name a route of another family, for example \
                 \"{AUTO_MODE_DEFAULT_MODEL}\""
            );
            return Ok(());
        }
        ensure!(
            !model.is_empty()
                && !model.contains(|char: char| char.is_whitespace() || "()".contains(char)),
            "[auto-mode-classifier] {key} {model:?} is neither a routing ID this router serves \
             nor a model ID (set the effort with its own key)"
        );
        // Named directly, an open-weights alias would skip its route's
        // guards and output limit.
        if let Some(routing_id) = model.strip_prefix(DERIVED_ALIAS_PREFIX) {
            anyhow::bail!(
                "[auto-mode-classifier] {key} {model:?} is model-router's internal name for an \
                 open-weights model; name its routing ID, {routing_id:?}, instead"
            );
        }
        ensure!(
            !names_auto_model(model)
                && !names_muse_model(model)
                && !is_muse_contributor_model(model)
                && !names_grok_model(model)
                && !names_gemini_model(model)
                && !names_claude_model(model),
            "[auto-mode-classifier] {key} {model:?} is not a configured route, and only GPT \
             models may be named directly; name the route that serves it (for example \
             \"{AUTO_MODE_DEFAULT_MODEL}\")"
        );
        Ok(())
    }

    fn validate_gpt_auth(&self, cliproxy: &UpstreamConfig) -> anyhow::Result<()> {
        if self.gpt.auth == GptAuth::Subscription {
            return Ok(());
        }
        ensure!(
            cliproxy.mode != UpstreamMode::External,
            "[gpt] auth = \"api-key\" requires [upstreams.{CLIPROXY_UPSTREAM}] mode = \"managed\" \
             (an external CLIProxyAPI owns its credentials; add a codex-api-key entry there \
             instead)"
        );
        if let Some(api_key) = &self.gpt.api_key {
            ensure!(
                !api_key.is_empty(),
                "[gpt] api-key in secrets.toml is empty"
            );
        }
        Ok(())
    }

    /// A program reaches `OpenAI` only through the managed child's payload
    /// rules, and only a GPT route has the programs
    /// ([`crate::cyber_access`]).
    fn validate_cyber_access(&self, cliproxy: &UpstreamConfig) -> anyhow::Result<()> {
        let external = cliproxy.mode == UpstreamMode::External;
        ensure!(
            self.gpt.daybreak.is_none() || !external,
            "[gpt] daybreak requires [upstreams.{CLIPROXY_UPSTREAM}] mode = \"managed\": the \
             managed CLIProxyAPI writes the program into each request"
        );
        for route in self
            .effective_models()
            .filter(|route| route.cyber_access.is_some())
        {
            ensure!(
                route.family == ModelFamily::Gpt,
                "model {} sets cyber-access, which only OpenAI's GPT models have",
                route.routing_id
            );
            ensure!(
                !external,
                "model {} sets cyber-access, which requires [upstreams.{CLIPROXY_UPSTREAM}] \
                 mode = \"managed\": the managed CLIProxyAPI writes the program into each \
                 request",
                route.routing_id
            );
        }
        Ok(())
    }

    /// `[gemini]` needs the upstream the router manages, which it gives the
    /// key.
    fn validate_gemini(&self, cliproxy: &UpstreamConfig) -> anyhow::Result<()> {
        if !self.gemini.enabled {
            return Ok(());
        }
        ensure!(
            cliproxy.mode != UpstreamMode::External,
            "[gemini] enabled = true requires [upstreams.{CLIPROXY_UPSTREAM}] mode = \"managed\": \
             the managed CLIProxyAPI is given the key"
        );
        if let Some(api_key) = &self.gemini.api_key {
            ensure!(
                !api_key.trim().is_empty(),
                "[gemini] api-key in secrets.toml is empty"
            );
        }
        Ok(())
    }

    /// A Gemini model only on a Gemini-family route, so the family's stream
    /// handling, search and Hydrogen billing gate apply, and that route
    /// only with `[gemini]` on and to one of the built-in models, the only
    /// ones the child's key entry declares. Never `auto` while it is on:
    /// the child resolves `auto` to whichever model is newest, so a Hydrogen
    /// request could leave named `auto` and pass the gate unchecked.
    fn validate_gemini_route(&self, route: &ModelRoute) -> anyhow::Result<()> {
        ensure!(
            !self.gemini.enabled || !names_auto_model(&route.upstream_model),
            "model {} routes to {:?}, which CLIProxyAPI resolves to whichever model is newest, \
             a Gemini one included; name the upstream model",
            route.routing_id,
            route.upstream_model
        );
        if route.family != ModelFamily::Gemini {
            ensure!(
                !names_gemini_model(&route.upstream_model),
                "model {} routes to Google's {:?} but declares family = {:?}; set family = \
                 \"gemini\" so the Gemini family's handling applies",
                route.routing_id,
                route.upstream_model,
                route.family.as_str()
            );
            return Ok(());
        }
        ensure!(
            self.gemini.enabled,
            "model {} declares family = \"gemini\" but [gemini] is not enabled; set [gemini] \
             enabled = true",
            route.routing_id
        );
        ensure!(
            is_built_in_gemini_model(&route.upstream_model),
            "model {} routes to {:?}, which is not a built-in Gemini model; the Gemini API key \
             serves only {}",
            route.routing_id,
            route.upstream_model,
            GEMINI_MODELS.map(|(model, _)| model).join(", ")
        );
        Ok(())
    }

    /// The Muse guards on one route: a Muse model only in the Muse family,
    /// and that family only when enabled. Also never `auto`, which can
    /// resolve to a Muse model, and a Contributor-mode model exactly when the
    /// route is a Muse one in Contributor mode, since Muse Code pairs that ID
    /// with its header. Those two are lifted only with `[muse]` off on an
    /// upstream the router configures: the managed child then serves no Meta
    /// model (`supervisor::upstream_config_yaml`) and the stub reaches none.
    /// An external instance's Meta logins and headers are its own.
    fn validate_muse_guards(
        &self,
        route: &ModelRoute,
        upstream_mode: UpstreamMode,
    ) -> anyhow::Result<()> {
        ensure!(
            route.family != ModelFamily::Muse || self.muse.enabled,
            "model {} declares family = \"muse\" but [muse] is not enabled; set [muse] \
             enabled = true",
            route.routing_id
        );
        if self.muse.enabled || upstream_mode == UpstreamMode::External {
            self.validate_muse_mode_guards(route)?;
        }
        ensure!(
            route.family == ModelFamily::Muse || !names_muse_model(&route.upstream_model),
            "model {} routes to Meta's {:?} but declares family = {:?}; set family = \
             \"muse\" so the Muse mode gate and search backend apply",
            route.routing_id,
            route.upstream_model,
            route.family.as_str()
        );
        Ok(())
    }

    /// The guards that matter whenever the upstream may serve Meta models.
    fn validate_muse_mode_guards(&self, route: &ModelRoute) -> anyhow::Result<()> {
        ensure!(
            !names_auto_model(&route.upstream_model),
            "model {} routes to {:?}, which CLIProxyAPI resolves to whichever model is \
             newest, a Muse one included; name the upstream model",
            route.routing_id,
            route.upstream_model
        );
        let contributor_model = is_muse_contributor_model(&route.upstream_model);
        if route.family == ModelFamily::Muse && self.muse.mode() == MuseMode::Contributor {
            ensure!(
                contributor_model,
                "model {} routes to {:?}, but [muse] contributor = true sends the Contributor \
                 header with every Meta request, which Muse Code pairs only with -contributor \
                 model IDs; route to the -contributor ID",
                route.routing_id,
                route.upstream_model
            );
        } else {
            ensure!(
                !contributor_model,
                "model {} routes to {:?}, a Muse Contributor-mode model, which Meta trains \
                 on; model-router sends those only from family = \"muse\" routes with [muse] \
                 contributor = true. Route to the model ID without -contributor",
                route.routing_id,
                route.upstream_model
            );
        }
        Ok(())
    }

    fn validate_openai_providers(&self, cliproxy: &UpstreamConfig) -> anyhow::Result<()> {
        if self.openai_providers.is_empty() {
            return Ok(());
        }
        ensure!(
            cliproxy.mode != UpstreamMode::External,
            "[[openai-providers]] requires [upstreams.{CLIPROXY_UPSTREAM}] mode = \"managed\" \
             (external CLIProxyAPI instances own their provider config; add the \
             openai-compatibility section there instead)"
        );
        let mut names = HashSet::new();
        for provider in &self.openai_providers {
            ensure!(
                !provider.name.is_empty(),
                "openai-provider name cannot be empty"
            );
            ensure!(
                provider.name.bytes().all(is_slug_byte),
                "openai-provider name {:?} may only contain alphanumerics, -, _, .",
                provider.name
            );
            ensure!(
                names.insert(&provider.name),
                "duplicate openai-provider name: {}",
                provider.name
            );
            validate_provider_base_url(&provider.name, &provider.base_url)?;
            if let Some(api_key) = &provider.api_key {
                ensure!(
                    !api_key.is_empty(),
                    "openai-provider {} has an empty api-key in secrets.toml",
                    provider.name
                );
            }
            ensure!(
                !provider.models.is_empty(),
                "openai-provider {} defines no models",
                provider.name
            );
            for model in &provider.models {
                ensure!(
                    !model.name.is_empty(),
                    "openai-provider {} has a model with an empty name",
                    provider.name
                );
                ensure!(
                    !model.routing_id.is_empty(),
                    "openai-provider {} model {} has an empty routing-id",
                    provider.name,
                    model.name
                );
                ensure!(
                    model.routing_id.bytes().all(is_slug_byte),
                    "openai-provider {} model {} routing-id {:?} may only contain \
                     alphanumerics, -, _, . (it becomes a CLIProxyAPI model alias)",
                    provider.name,
                    model.name,
                    model.routing_id
                );
                ensure!(
                    !model.display_name.is_empty(),
                    "openai-provider {} model {} has an empty display-name",
                    provider.name,
                    model.name
                );
                // The route carries an alias; the name is what reaches the
                // host, so the Contributor guard checks it here. A plain Muse
                // name stays allowed: on Meta's pay-per-token Model API (and
                // hosts reselling it) the plain ID is Standard mode.
                // `[muse] contributor` covers the Muse Code login only: no
                // provider request carries the Contributor header.
                ensure!(
                    !is_muse_contributor_model(&model.name),
                    "openai-provider {} model {:?} is a Muse Contributor-mode model, which \
                     Meta trains on; [muse] contributor covers only the Muse Code login. Use \
                     the model ID without -contributor",
                    provider.name,
                    model.name
                );
                if let Some(min) = model.min_context_window {
                    ensure!(
                        min > 0,
                        "openai-provider {} model {} min-context-window must be greater than zero",
                        provider.name,
                        model.name
                    );
                    ensure!(
                        is_openrouter(&provider.base_url),
                        "openai-provider {} model {} sets min-context-window, which only \
                         OpenRouter supports (it pins the sub-providers OpenRouter may route \
                         to); a host without sub-provider routing serves one window — set \
                         `context-window` instead",
                        provider.name,
                        model.name
                    );
                }
                ensure!(
                    model.max_output_tokens != Some(0),
                    "openai-provider {} model {} max-output-tokens must be greater than zero",
                    provider.name,
                    model.name
                );
            }
        }
        Ok(())
    }

    #[must_use]
    #[allow(clippy::too_many_lines)] // one literal template
    pub fn template() -> String {
        let defaults = Self::default();
        format!(
            r#"# model-router configuration
# The router refuses all non-loopback bind addresses.
# Default: {bind_address}
# bind-address = "{bind_address}"

# Default: {port}
# port = {port}

# Claude requests are forwarded here with their original body and credentials.
# Default: "{anthropic_base}"
# anthropic-upstream-base = "{anthropic_base}"

# Named upstreams default to one managed CLIProxyAPI upstream when this table
# is absent. Managed mode is started by the supervisor and binds its child to
# loopback on the configured port.
#[upstreams.cliproxy]
#mode = "managed"
#port = 8317

# Stub mode uses the built-in protocol smoke-test backend.
#[upstreams.cliproxy]
#mode = "stub"

{providers}# Maximum accepted inbound request-body size in bytes. Oversized requests get
# a 413 error instead of being buffered without bound.
# Default: {max_request_body_bytes}
# max-request-body-bytes = {max_request_body_bytes}

# Ingress token: the router only accepts requests under the /t/<token>/ path
# prefix (ANTHROPIC_BASE_URL includes it), so other local processes cannot
# spend your Codex subscription through the loopback port. When unset,
# `serve` uses a create-once random token stored in the state dir. Set it
# only to pin a known value; URL-safe characters only.
# ingress-token = "replace-with-a-random-token"

# GPT routing is exact-match only. Requests for every other model go to
# Anthropic.
{models}
# Claude Code implements its WebSearch tool as a side call that runs the
# server-side web_search tool on the session model. The router matches the
# search backend to the agent that asked: GPT-origin searches are answered
# from the Codex search backend (/v1/alpha/search) in a few seconds with
# structured links, Claude-origin searches stay on Anthropic — that is
# "alpha", the default. "scrape" answers GPT-origin searches through the LLM
# upstream and recovers links from the response text (also the automatic
# fallback when the alpha call fails). "off" disables all of it (GPT-session
# searches become slow and Claude Code shows "No links found."). Grok and
# Muse searches stay with their vendor even under "off"; only disabling
# the family stops them. A Gemini agent's searches go to Google Search
# grounding on the Gemini key, under any mode.
#[web-search]
# Default: "alpha"
#mode = "alpha"

# How the built-in GPT routes authenticate. "subscription" (the default)
# spends your ChatGPT plan through the Codex login (`model-router login`).
# "api-key" bills an OpenAI API key per token instead (managed mode only);
# any Codex login is then ignored. The key goes in secrets.toml, never here:
#   [gpt]
#   api-key = "sk-..."
# With either, the router reads the account's Codex model catalog from
# OpenAI's Codex backend (chatgpt.com), as Codex does: with the Codex login
# for the Ultrafast tier and Daybreak, with the API key for Daybreak alone
# (and not at all with a key under `daybreak = false`).
#[gpt]
# Default: "subscription"
#auth = "api-key"
# OpenAI Daybreak (Trusted Access for Cyber), for accounts OpenAI has
# approved: fewer cyber refusals on the models the approval covers. On a
# personal account OpenAI may train on Daybreak sessions even with model
# training turned off.
# true: each GPT model's requests select the Daybreak program the
# account's own Codex model catalog lists for it, as Codex's Daybreak
# setting does; a model it lists none for selects nothing.
# false: every GPT model's requests select standard safeguards.
# Unset: the router selects nothing and OpenAI decides. On an API project
# with the access a model needs, that is Daybreak on GPT-6 Sol and Luna
# (Blue or Red) and on GPT-6 Astra and GPT-6.1 Sol (Red); OpenAI does not
# say what it is on the subscription sign-in.
# `doctor` shows what each model selects. The managed CLIProxyAPI only.
# Default: unset
#daybreak = true
# To name one model's program yourself, set cyber-access on its route: it
# wins over `daybreak`. The values are OpenAI's `access_programs.cyber`:
# "standard", "daybreak_blue" (what every general-purpose GPT model in
# OpenAI's guide takes for Daybreak, with Blue or Red approval) or
# "daybreak_red" (its cyber-specialised models). A request that selects a
# program the model or the account lacks fails.
#[[model-overrides]]
#routing-id = "gpt-6-sol"
#cyber-access = "daybreak_blue"

{grok}
{muse}
{gemini}
# Experimental, off by default. In auto mode, once a session has a routed
# reply with tool calls, Claude Code checks those calls and every later one
# with Sonnet on your Claude plan. With this on, the router checks routed
# replies' tool calls itself, on the models below (spending their quota). A
# call it gets no verdict on is denied; the agent may retry it. On a
# misconfiguration, or a request it cannot judge faithfully, it stays out
# and the session falls back to Claude Code's own classifier.
#[auto-mode-classifier]
# Default: false
#enabled = true
# The judge: a routing ID (not a Gemini one), or a GPT model CLIProxyAPI
# serves without one.
# Default: "{auto_mode_model}"
#model = "{auto_mode_model}"
# Default: "{auto_mode_effort}"
#effort = "medium"
# "priority" (or "fast") may answer sooner on Codex, at more usage, as does
# naming a -fast route above.
# Default: unset
#service-tier = "priority"
# The screen classifies each call first. Its allow is final; anything else
# goes on to the judge. "" turns it off.
# Default: "{auto_mode_screen}"
#screen-model = ""
# Default: "{auto_mode_effort}"
#screen-effort = "medium"
# Default: unset
#screen-service-tier = "priority"

#[capture]
# Capture is off by default. Captures include prompt and response bodies; keep
# the file private. Credential and cookie header values are always redacted.
# Default: false
#enabled = false
# A relative path is resolved against the state directory
# (~/.local/state/model-router by default).
# Default: "{capture_file}"
#file = "{capture_file}"
# Maximum response-body bytes retained per request. Streaming to the client is
# never truncated; capture records mark when this limit was reached.
# Default: {capture_max_response_body_bytes}
#max-response-body-bytes = {capture_max_response_body_bytes}
"#,
            bind_address = defaults.bind_address,
            port = defaults.port,
            max_request_body_bytes = defaults.max_request_body_bytes,
            anthropic_base = defaults.anthropic_upstream_base,
            models = template_models_section(&defaults.models),
            providers = TEMPLATE_PROVIDERS_SECTION,
            grok = template_grok_section(),
            muse = template_muse_section(),
            gemini = template_gemini_section(),
            auto_mode_model = AUTO_MODE_DEFAULT_MODEL,
            auto_mode_screen = AUTO_MODE_DEFAULT_SCREEN_MODEL,
            auto_mode_effort = AUTO_MODE_DEFAULT_EFFORT,
            capture_file = defaults.capture.file.display(),
            capture_max_response_body_bytes = defaults.capture.max_response_body_bytes,
        )
    }
}

/// Never surfaces the raw toml error: its Display quotes the offending
/// source line, which can contain an api-key (e.g. an unterminated string
/// while pasting one). Reports location + message only.
fn parse_toml_sanitized<T: serde::de::DeserializeOwned>(
    contents: &str,
    path: &Path,
) -> anyhow::Result<T> {
    toml::from_str(contents).map_err(|error| {
        let location = error.span().map_or_default(|span| {
            let prefix = &contents[..span.start.min(contents.len())];
            let line = prefix.matches('\n').count() + 1;
            let column = prefix.rsplit('\n').next().map_or(0, str::len) + 1;
            format!(" at line {line}, column {column}")
        });
        // A key pasted without quotes is the common slip in secrets.toml.
        let hint = if error.message().contains("must be quoted") {
            " (wrap the value in double quotes)"
        } else {
            ""
        };
        anyhow::anyhow!(
            "failed to parse {}{location}: {}{hint}",
            path.display(),
            error.message()
        )
    })
}

/// The charset shared by every identifier that becomes a `CLIProxyAPI` name.
fn is_slug_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
}

fn validate_anthropic_base_url(value: &str) -> anyhow::Result<()> {
    let url = reqwest::Url::parse(value).context("anthropic-upstream-base is not a valid URL")?;
    ensure!(
        matches!(url.scheme(), "http" | "https"),
        "anthropic-upstream-base must start with http:// or https://"
    );
    ensure!(
        url.host_str().is_some(),
        "anthropic-upstream-base has no host"
    );
    ensure!(
        url.query().is_none(),
        "anthropic-upstream-base cannot carry a query string"
    );
    Ok(())
}

fn validate_cliproxy_base_url(value: &str) -> anyhow::Result<()> {
    const FIELD: &str = "[upstreams.cliproxy] base-url";
    const BOUNDARY: &str = "[upstreams.cliproxy] base-url must use a loopback IP literal \
        (127.0.0.0/8 or ::1); hostnames (including localhost) and non-loopback \
        addresses are rejected because this is the GPT credential injection boundary";

    let url = reqwest::Url::parse(value).with_context(|| format!("invalid {FIELD}; {BOUNDARY}"))?;
    ensure!(
        matches!(url.scheme(), "http" | "https"),
        "{FIELD} must start with http:// or https://; {BOUNDARY}"
    );
    let host = url
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("{FIELD} has no host; {BOUNDARY}"))?;
    let ip_literal = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    let ip = ip_literal
        .parse::<IpAddr>()
        .map_err(|_| anyhow::anyhow!("{FIELD} host {host:?} is not an IP; {BOUNDARY}"))?;
    ensure!(
        ip.is_loopback(),
        "{FIELD} host {host:?} is not loopback; {BOUNDARY}"
    );
    Ok(())
}

fn validate_cliproxy_upstream(upstream: &UpstreamConfig) -> anyhow::Result<()> {
    match upstream.mode {
        UpstreamMode::External => {
            let base_url = upstream.base_url.as_deref().ok_or_else(|| {
                anyhow::anyhow!(
                    "[upstreams.{CLIPROXY_UPSTREAM}] base-url is required when mode = \"external\""
                )
            })?;
            validate_cliproxy_base_url(base_url)?;
            if let Some(api_key) = &upstream.api_key {
                ensure!(
                    !api_key.is_empty(),
                    "[upstreams.{CLIPROXY_UPSTREAM}] api-key cannot be empty"
                );
                crate::headers::GptUpstreamCredential::new(api_key).with_context(|| {
                    format!(
                        "[upstreams.{CLIPROXY_UPSTREAM}] api-key is not a valid HTTP header value"
                    )
                })?;
            }
        }
        mode @ (UpstreamMode::Managed | UpstreamMode::Stub) => {
            let mode = mode.as_str();
            ensure!(
                upstream.base_url.is_none(),
                "[upstreams.{CLIPROXY_UPSTREAM}] base-url must be absent when mode = {mode:?}"
            );
            ensure!(
                upstream.api_key.is_none(),
                "[upstreams.{CLIPROXY_UPSTREAM}] api-key must be absent when mode = {mode:?}"
            );
        }
    }
    Ok(())
}

/// The effort levels `CLIProxyAPI` knows (`internal/thinking`): it answers
/// any other `output_config.effort` with a 400.
const CLASSIFIER_EFFORTS: [&str; 8] = [
    "none", "auto", "minimal", "low", "medium", "high", "xhigh", "max",
];

/// An `[auto-mode-classifier]` effort is one of [`CLASSIFIER_EFFORTS`],
/// which also fit the `model(effort)` grammar Grok routes carry it in.
fn validate_classifier_effort(key: &str, effort: Option<&str>) -> anyhow::Result<()> {
    if let Some(effort) = effort {
        ensure!(
            CLASSIFIER_EFFORTS.contains(&effort),
            "[auto-mode-classifier] {key} must be one of {}; found {effort:?}",
            CLASSIFIER_EFFORTS.join(", ")
        );
    }
    Ok(())
}

/// An `[auto-mode-classifier]` service tier is `"priority"` or `"fast"`,
/// which `CLIProxyAPI` sends as `"priority"`; it drops any other silently.
fn validate_classifier_service_tier(key: &str, tier: Option<&str>) -> anyhow::Result<()> {
    if let Some(tier) = tier {
        ensure!(
            ["priority", "fast"].contains(&tier),
            "[auto-mode-classifier] {key} must be \"priority\" (or \"fast\", the same tier); \
             found {tier:?}"
        );
    }
    Ok(())
}

fn validate_provider_base_url(provider: &str, value: &str) -> anyhow::Result<()> {
    let url = reqwest::Url::parse(value)
        .with_context(|| format!("openai-provider {provider} base-url is not a valid URL"))?;
    ensure!(
        url.scheme() == "https",
        "openai-provider {provider} base-url must use https (remote host receiving your \
         provider API key); found {value:?}"
    );
    ensure!(
        url.host_str().is_some(),
        "openai-provider {provider} base-url has no host"
    );
    Ok(())
}

/// Test fixture: a parsed and prepared config, panicking on any error.
#[cfg(test)]
pub(crate) fn parse_and_prepare(source: &str) -> Config {
    let mut config: Config = toml::from_str(source).unwrap();
    config.prepare().unwrap();
    config
}

#[cfg(test)]
mod tests {
    use super::catalog::is_retired_gpt_route;
    use super::*;
    use crate::service_tier::ServiceTier;

    /// A supported external `CLIProxyAPI` upstream, as a config fragment.
    const EXTERNAL_UPSTREAM: &str =
        "[upstreams.cliproxy]\nmode = \"external\"\nbase-url = \"http://127.0.0.1:8317\"\n";

    fn prepare_error(source: &str) -> String {
        let mut config: Config = toml::from_str(source).unwrap();
        format!("{:#}", config.prepare().unwrap_err())
    }

    #[test]
    fn absent_upstreams_table_defaults_to_managed_cliproxy() {
        let config = parse_and_prepare("");
        assert_eq!(config.upstreams.keys().collect::<Vec<_>>(), ["cliproxy"]);
        assert_eq!(config.upstreams["cliproxy"], UpstreamConfig::default());
    }

    #[test]
    fn web_search_defaults_to_alpha_and_parses_every_mode() {
        assert_eq!(Config::default().web_search.mode, WebSearchMode::Alpha);
        for (source, mode) in [
            ("alpha", WebSearchMode::Alpha),
            ("scrape", WebSearchMode::Scrape),
            ("off", WebSearchMode::Off),
        ] {
            let config = parse_and_prepare(&format!("[web-search]\nmode = \"{source}\""));
            assert_eq!(config.web_search.mode, mode);
        }
        assert!(toml::from_str::<Config>("[web-search]\nmode = \"bogus\"").is_err());
    }

    #[test]
    fn rejects_non_loopback_bind() {
        let config: Config = toml::from_str("bind-address = \"0.0.0.0\"").unwrap();
        assert!(Config::validate(&config).is_err());
    }

    #[test]
    fn template_parses_to_the_defaults_when_left_commented() {
        let config = parse_and_prepare(&Config::template());
        let defaults = Config::default();
        assert_eq!(config.port, defaults.port);
        assert_eq!(config.upstreams, defaults.upstreams);
        assert_eq!(config.models, defaults.models);
    }

    #[test]
    fn unknown_upstream_name_is_rejected() {
        let config: Config = toml::from_str(
            r#"
                [upstreams.other]
                mode = "stub"
            "#,
        )
        .unwrap();
        let error = config.validate().unwrap_err().to_string();
        assert!(error.contains("only the upstream name `cliproxy` is supported today"));
        assert!(error.contains("other"));
    }

    #[test]
    fn route_referencing_unsupported_upstream_is_rejected() {
        for table in ["models", "model-overrides"] {
            let error = prepare_error(&format!(
                r#"
                    [upstreams.cliproxy]
                    mode = "stub"

                    [[{table}]]
                    routing-id = "claude-gpt-test"
                    upstream = "other"
                    upstream-model = "gpt-test"
                    display-name = "GPT Test"
                "#
            ));
            assert!(
                error.contains("only `cliproxy` is supported today"),
                "{error}"
            );
            assert!(error.contains("other"), "{error}");
        }
    }

    #[test]
    fn explicit_empty_upstreams_table_is_rejected() {
        let error = prepare_error("[upstreams]");
        assert!(error.contains("upstreams must define `cliproxy`"));
    }

    #[test]
    fn managed_and_stub_reject_external_only_fields() {
        for (mode, field) in [
            ("managed", "base-url = \"http://127.0.0.1:8317\""),
            ("managed", "api-key = \"secret\""),
            ("stub", "base-url = \"http://127.0.0.1:8317\""),
            ("stub", "api-key = \"secret\""),
        ] {
            let config: Config =
                toml::from_str(&format!("[upstreams.cliproxy]\nmode = {mode:?}\n{field}")).unwrap();
            let error = config.validate().unwrap_err().to_string();
            let field_name = field.split_once(' ').unwrap().0;
            assert!(error.contains(field_name), "{error}");
            assert!(error.contains(&format!("mode = {mode:?}")), "{error}");
        }
    }

    #[test]
    fn external_requires_base_url() {
        let config: Config = toml::from_str(
            r#"
                [upstreams.cliproxy]
                mode = "external"
            "#,
        )
        .unwrap();
        let error = config.validate().unwrap_err().to_string();
        assert!(error.contains("base-url is required when mode = \"external\""));
    }

    #[test]
    fn external_accepts_loopback_ip_literals_and_optional_credential() {
        for base in [
            "http://127.0.0.1:8317",
            "http://127.42.0.9:8317",
            "http://[::1]:8317",
        ] {
            parse_and_prepare(&format!(
                r#"
                    [upstreams.cliproxy]
                    mode = "external"
                    base-url = {base:?}
                    api-key = "local-gateway-secret"
                "#
            ));
        }
    }

    #[test]
    fn external_rejects_empty_or_invalid_api_key() {
        for api_key in ["", "line\nfeed"] {
            let config: Config = toml::from_str(&format!(
                r#"
                    [upstreams.cliproxy]
                    mode = "external"
                    base-url = "http://127.0.0.1:8317"
                    api-key = {api_key:?}
                "#
            ))
            .unwrap();
            let error = format!("{:#}", config.validate().unwrap_err());
            assert!(error.contains("api-key"), "{error}");
        }
    }

    #[test]
    fn external_rejects_hostnames_and_non_loopback_ips() {
        for base in [
            "http://localhost:8317",
            "http://cliproxy.internal:8317",
            "http://10.0.0.2:8317",
            "http://[2001:db8::1]:8317",
        ] {
            let config: Config = toml::from_str(&format!(
                r#"
                    [upstreams.cliproxy]
                    mode = "external"
                    base-url = {base:?}
                "#
            ))
            .unwrap();
            let error = config.validate().unwrap_err().to_string();
            assert!(error.contains("[upstreams.cliproxy] base-url"), "{error}");
            assert!(error.contains("loopback IP literal"), "{error}");
            assert!(error.contains("credential injection boundary"), "{error}");
        }
    }

    #[test]
    fn anthropic_upstream_base_must_be_a_plain_http_url() {
        for base in [
            "api.anthropic.com",
            "ftp://x.example",
            "https://",
            "https://x.example/?q=1",
        ] {
            let config: Config =
                toml::from_str(&format!("anthropic-upstream-base = {base:?}")).unwrap();
            let error = config.validate().unwrap_err().to_string();
            assert!(error.contains("anthropic-upstream-base"), "{base}: {error}");
        }
        parse_and_prepare("anthropic-upstream-base = \"https://proxy.example/v1\"");
    }

    #[test]
    fn removed_flat_fields_and_unknown_nested_fields_are_rejected() {
        for source in [
            "gpt-upstream-base = \"stub\"",
            "gpt-upstream-api-key = \"secret\"",
            "[upstreams.cliproxy]\nmode = \"stub\"\nextra = true",
            "[[models]]\nrouting-id = \"route\"\nupstream-model = \"model\"\ndisplay-name = \"Model\"\nextra = true",
            "[grok]\nenabled = true\nnope = 1",
            "[muse]\nenabled = true\nnope = 1",
            // The deprecated Grok scaling key never existed for Muse.
            "[muse]\nenabled = true\ncontext-window-scaling = true",
            "[[models]]\nrouting-id = \"a\"\nupstream-model = \"m\"\ndisplay-name = \"A\"\nfamily = \"claude\"",
            // The key lives in secrets.toml only.
            "[gemini]\nenabled = true\napi-key = \"k\"",
            "[gemini]\nenabled = true\nnope = 1",
        ] {
            assert!(
                toml::from_str::<Config>(source).is_err(),
                "accepted {source:?}"
            );
        }
    }

    #[test]
    fn parse_errors_never_echo_config_source() {
        // An unterminated api-key string is the realistic slip while pasting
        // a secret; the raw toml error would quote the whole source line.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[[openai-providers]]\nname = \"p\"\napi-key = \"sk-SENTINEL-DO-NOT-PRINT\n",
        )
        .unwrap();
        let error = format!("{:#}", Config::load(&path).unwrap_err());
        assert!(!error.contains("SENTINEL"), "{error}");
        assert!(error.contains("failed to parse"), "{error}");
        assert!(error.contains("line 3"), "{error}");

        // The same sanitization covers secrets.toml (where keys actually live).
        std::fs::write(
            path.with_file_name("secrets.toml"),
            "[openai-providers]\np = \"sk-SENTINEL\n",
        )
        .unwrap();
        std::fs::write(&path, provider_toml(KIMI_MODEL)).unwrap();
        let error = format!("{:#}", Config::load(&path).unwrap_err());
        assert!(!error.contains("SENTINEL"), "{error}");
        assert!(error.contains("secrets.toml"), "{error}");
    }

    #[test]
    fn a_route_s_cyber_access_is_read_from_its_override_and_shared_with_its_twins() {
        let defaults = parse_and_prepare("");
        assert_eq!(defaults.gpt.daybreak, None);
        assert!(
            defaults
                .effective_models()
                .chain(&defaults.opt_in_models)
                .all(|route| route.cyber_access.is_none())
        );

        let config = parse_and_prepare(
            "[[model-overrides]]\nrouting-id = \"gpt-6.2-sol\"\ncyber-access = \"daybreak_red\"\n\
             [[model-overrides]]\nrouting-id = \"gpt-6-luna\"\ncyber-access = \"standard\"\n",
        );
        let program = |id: &str| config.route(id).unwrap().cyber_access;
        assert_eq!(program("gpt-6.2-sol"), Some(CyberAccess::DaybreakRed));
        assert_eq!(program("gpt-6.2-sol-fast"), Some(CyberAccess::DaybreakRed));
        assert_eq!(
            program("gpt-6.2-sol-ultrafast"),
            Some(CyberAccess::DaybreakRed)
        );
        assert_eq!(program("gpt-6-luna-fast"), Some(CyberAccess::Standard));
        assert_eq!(program("gpt-6.2-astra"), None);
        // The route keeps everything else it had.
        assert_eq!(
            config.route("gpt-6.2-sol").unwrap().context_window,
            defaults.route("gpt-6.2-sol").unwrap().context_window
        );

        // The values are the API's own spelling, and nothing else.
        let error = toml::from_str::<Config>(
            "[[model-overrides]]\nrouting-id = \"gpt-6-sol\"\ncyber-access = \"daybreak-blue\"\n",
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("daybreak_blue"), "{error}");
    }

    #[test]
    fn cyber_access_needs_a_gpt_route_on_the_managed_child() {
        let named = "[[model-overrides]]\nrouting-id = \"gpt-6-sol\"\n\
                     cyber-access = \"daybreak_blue\"\n";
        // Either sign-in can name a model's program.
        let api_key = parse_and_prepare(&format!("[gpt]\nauth = \"api-key\"\n{named}"));
        assert_eq!(
            api_key.route("gpt-6-sol").unwrap().cyber_access,
            Some(CyberAccess::DaybreakBlue)
        );
        for (source, daybreak) in [("true", Some(true)), ("false", Some(false))] {
            let config = parse_and_prepare(&format!("[gpt]\ndaybreak = {source}\n"));
            assert_eq!(config.gpt.daybreak, daybreak);
        }
        // An API key has a catalog to go by too.
        for (source, daybreak) in [("true", Some(true)), ("false", Some(false))] {
            let config =
                parse_and_prepare(&format!("[gpt]\nauth = \"api-key\"\ndaybreak = {source}\n"));
            assert_eq!(config.gpt.daybreak, daybreak);
        }
        for source in [
            format!("[gpt]\ndaybreak = true\n{EXTERNAL_UPSTREAM}"),
            format!("[gpt]\ndaybreak = false\n{EXTERNAL_UPSTREAM}"),
            format!("{named}{EXTERNAL_UPSTREAM}"),
        ] {
            let error = prepare_error(&source);
            assert!(error.contains("mode = \"managed\""), "{error}");
        }
        let error = prepare_error(
            "[grok]\nenabled = true\n[[model-overrides]]\nrouting-id = \"my-grok\"\n\
             upstream-model = \"grok-4.7\"\ndisplay-name = \"G\"\nfamily = \"grok\"\n\
             cyber-access = \"standard\"\n",
        );
        assert!(
            error.contains("my-grok sets cyber-access, which only OpenAI's GPT models have"),
            "{error}"
        );
    }

    #[test]
    fn gpt_api_key_loads_only_under_api_key_auth() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let secrets = path.with_file_name("secrets.toml");
        std::fs::write(&secrets, "[gpt]\napi-key = \"sk-live\"\n").unwrap();

        // Subscription (the default) never reads the key.
        std::fs::write(&path, "").unwrap();
        let config = Config::load(&path).unwrap();
        assert_eq!(config.gpt.auth, GptAuth::Subscription);
        assert_eq!(config.gpt.api_key, None);

        std::fs::write(&path, "[gpt]\nauth = \"api-key\"\n").unwrap();
        let config = Config::load(&path).unwrap();
        assert_eq!(config.gpt.auth, GptAuth::ApiKey);
        assert_eq!(config.gpt.api_key.as_deref(), Some("sk-live"));

        // A missing key loads (doctor reports it); an empty one is an error.
        std::fs::remove_file(&secrets).unwrap();
        assert_eq!(Config::load(&path).unwrap().gpt.api_key, None);
        std::fs::write(&secrets, "[gpt]\napi-key = \"\"\n").unwrap();
        let error = Config::load(&path).unwrap_err().to_string();
        assert!(error.contains("[gpt] api-key"), "{error}");
    }

    #[test]
    fn gpt_api_key_auth_requires_managed_mode_and_stays_out_of_the_config() {
        let error = toml::from_str::<Config>(
            "[gpt]\nauth = \"api-key\"\n\n[upstreams.cliproxy]\nmode = \"external\"\nbase-url = \"http://127.0.0.1:8317\"\n",
        )
        .unwrap()
        .prepare()
        .unwrap_err()
        .to_string();
        assert!(error.contains("managed"), "{error}");
        assert!(toml::from_str::<Config>("[gpt]\napi-key = \"sk-inline\"\n").is_err());
    }

    #[test]
    fn unquoted_secret_gets_a_quoting_hint() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[gpt]\nauth = \"api-key\"\n").unwrap();
        std::fs::write(
            path.with_file_name("secrets.toml"),
            "[gpt]\napi-key = sk-SENTINEL-DO-NOT-PRINT\n",
        )
        .unwrap();
        let error = format!("{:#}", Config::load(&path).unwrap_err());
        assert!(error.contains("double quotes"), "{error}");
        assert!(!error.contains("SENTINEL"), "{error}");
    }

    #[test]
    fn secrets_file_attaches_keys_by_provider_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, provider_toml(KIMI_MODEL)).unwrap();
        // No secrets file: provider loads keyless.
        assert_eq!(
            Config::load(&path).unwrap().openai_providers[0].api_key,
            None
        );
        // Matching entry attaches; unmatched names only warn.
        std::fs::write(
            path.with_file_name("secrets.toml"),
            "[openai-providers]\nfireworks = \"fw-live\"\nghost = \"unused\"\n",
        )
        .unwrap();
        let config = Config::load(&path).unwrap();
        assert_eq!(
            config.openai_providers[0].api_key.as_deref(),
            Some("fw-live")
        );
    }

    #[test]
    fn legacy_codex_upstream_and_routes_normalize_via_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
                [upstreams.codex]
                mode = "stub"

                [[models]]
                routing-id = "claude-gpt-test"
                upstream = "codex"
                upstream-model = "gpt-test"
                display-name = "GPT Test"
            "#,
        )
        .unwrap();
        let config = Config::load(&path).unwrap();
        assert_eq!(config.upstreams.keys().collect::<Vec<_>>(), ["cliproxy"]);
        assert_eq!(config.upstreams["cliproxy"].mode, UpstreamMode::Stub);
        assert_eq!(config.models[0].upstream, "cliproxy");
        assert_eq!(config.cliproxy_upstream().mode, UpstreamMode::Stub);
    }

    #[test]
    fn defining_both_legacy_and_new_upstream_keys_is_rejected() {
        let error = prepare_error(
            r#"
                [upstreams.codex]
                mode = "stub"
                [upstreams.cliproxy]
                mode = "managed"
            "#,
        );
        assert!(error.contains("both"), "{error}");
        assert!(error.contains("keep only `cliproxy`"), "{error}");
    }

    fn provider_toml(models: &str) -> String {
        format!(
            r#"
                [[openai-providers]]
                name = "fireworks"
                base-url = "https://api.fireworks.ai/inference/v1"
                {models}
            "#
        )
    }

    const KIMI_MODEL: &str = r#"
        [[openai-providers.models]]
        name = "accounts/fireworks/models/kimi-k2p7"
        routing-id = "kimi-k2.7"
        display-name = "Kimi K2.7"
    "#;

    #[test]
    fn provider_models_become_derived_routes_with_namespaced_aliases() {
        let config = parse_and_prepare(&provider_toml(KIMI_MODEL));
        assert_eq!(
            config.generated_models.len(),
            1 + SHIPPED_GPT_ROUTES.len(),
            "the route and the -fast twins"
        );
        let route = &config.generated_models[0];
        assert_eq!(route.routing_id, "kimi-k2.7");
        assert_eq!(route.upstream, "cliproxy");
        assert_eq!(route.upstream_model, "openai-compat--kimi-k2.7");
        assert_eq!(route.display_name, "Kimi K2.7");
        // Derived routes participate in routing alongside the defaults.
        let decision = crate::routing::decide(&config, br#"{"model":"kimi-k2.7"}"#);
        assert_eq!(
            decision.route.unwrap().upstream_model,
            "openai-compat--kimi-k2.7"
        );
        let default_still_routes = crate::routing::decide(&config, br#"{"model":"gpt-5.6-sol"}"#);
        assert!(default_still_routes.route.is_some());
    }

    #[test]
    fn providers_are_rejected_in_external_mode_only() {
        let toml = format!(
            r#"
                [upstreams.cliproxy]
                mode = "external"
                base-url = "http://127.0.0.1:8317"
                {}
            "#,
            provider_toml(KIMI_MODEL)
        );
        let error = prepare_error(&toml);
        assert!(error.contains("mode = \"managed\""), "{error}");
        // Stub mode is the test backend; providers are allowed so routing can
        // be exercised without a live child.
        let toml = format!(
            r#"
                [upstreams.cliproxy]
                mode = "stub"
                {}
            "#,
            provider_toml(KIMI_MODEL)
        );
        parse_and_prepare(&toml);
    }

    #[test]
    fn provider_base_url_must_be_https() {
        for base in ["http://api.fireworks.ai/v1", "ftp://x.example", "not a url"] {
            let toml =
                provider_toml(KIMI_MODEL).replace("https://api.fireworks.ai/inference/v1", base);
            let error = prepare_error(&toml);
            assert!(error.contains("base-url"), "{base}: {error}");
        }
    }

    #[test]
    fn provider_field_validation_rejects_bad_values() {
        let toml = provider_toml(KIMI_MODEL).replace("fireworks", "fire works!");
        let error = prepare_error(&toml);
        assert!(error.contains("may only contain"), "{error}");
        // api-key belongs in secrets.toml, never in the config file.
        let toml = provider_toml(KIMI_MODEL).replace(
            "[[openai-providers]]",
            "[[openai-providers]]\napi-key = \"nope\"",
        );
        assert!(
            toml::from_str::<Config>(&toml).is_err(),
            "inline api-key must be rejected"
        );
        let error = prepare_error(&provider_toml("models = []"));
        assert!(error.contains("defines no models"), "{error}");
    }

    #[test]
    fn min_context_window_is_positive_and_openrouter_only() {
        let error = prepare_error(&provider_toml(KIMI_MODEL).replace(
            "display-name = \"Kimi K2.7\"",
            "display-name = \"Kimi K2.7\"\nmin-context-window = 1000000",
        ));
        assert!(error.contains("only OpenRouter supports"), "{error}");
        let error = prepare_error(&kimi_toml("min-context-window = 0"));
        assert!(error.contains("greater than zero"), "{error}");
    }

    #[test]
    fn max_output_tokens_reaches_the_route_and_must_be_positive() {
        let config = parse_and_prepare(&kimi_toml("max-output-tokens = 8192"));
        let route = config
            .generated_models
            .iter()
            .find(|route| route.routing_id == "kimi-k3")
            .unwrap();
        assert_eq!(route.max_output_tokens, Some(8192));
        // A hand-written route to the same alias reaches the same host.
        let config = parse_and_prepare(&format!(
            "{}\n[[model-overrides]]\nrouting-id = \"kimi-judge\"\nupstream = \"cliproxy\"\n\
             upstream-model = \"openai-compat--kimi-k3\"\ndisplay-name = \"Kimi judge\"\n\
             [[model-overrides]]\nrouting-id = \"kimi-low\"\nupstream = \"cliproxy\"\n\
             upstream-model = \"openai-compat--kimi-k3(low)\"\ndisplay-name = \"Kimi low\"\n",
            kimi_toml("max-output-tokens = 8192")
        ));
        for routing_id in ["kimi-judge", "kimi-low"] {
            assert_eq!(
                config.route(routing_id).unwrap().max_output_tokens,
                Some(8192),
                "{routing_id}"
            );
        }
        let error = prepare_error(&kimi_toml("max-output-tokens = 0"));
        assert!(error.contains("greater than zero"), "{error}");
    }

    #[test]
    fn is_openrouter_matches_the_exact_host_only() {
        assert!(is_openrouter("https://openrouter.ai/api/v1"));
        assert!(!is_openrouter("https://openrouter.ai.example.com/api/v1"));
        assert!(!is_openrouter("https://api.fireworks.ai/inference/v1"));
    }

    #[test]
    fn duplicate_provider_names_and_routing_ids_are_rejected() {
        // Same provider name, distinct routing-ids: the provider-name check fires.
        let second = provider_toml(KIMI_MODEL).replace("kimi-k2.7", "kimi-other");
        let error = prepare_error(&format!("{}\n{}", provider_toml(KIMI_MODEL), second));
        assert!(error.contains("duplicate openai-provider name"), "{error}");
        // Distinct provider names, same routing-id: the routing-id check fires.
        let second = provider_toml(KIMI_MODEL).replace("\"fireworks\"", "\"together\"");
        let error = prepare_error(&format!("{}\n{}", provider_toml(KIMI_MODEL), second));
        assert!(
            error.contains("duplicate model routing-id: kimi-k2.7"),
            "{error}"
        );
        // A provider colliding with a built-in route.
        let error = prepare_error(&provider_toml(
            r#"
                [[openai-providers.models]]
                name = "some/upstream-model"
                routing-id = "gpt-5.6-sol"
                display-name = "Impostor"
            "#,
        ));
        assert!(
            error.contains("duplicate model routing-id: gpt-5.6-sol"),
            "{error}"
        );
    }

    #[test]
    fn prepare_is_idempotent_across_legacy_normalization() {
        let mut config: Config = toml::from_str(
            "[upstreams.codex]\nmode = \"stub\"\n\n[[models]]\nrouting-id = \"r\"\nupstream = \"codex\"\nupstream-model = \"m\"\ndisplay-name = \"M\"\n",
        )
        .unwrap();
        config.prepare().unwrap();
        config.prepare().unwrap();
        assert_eq!(config.upstreams.keys().collect::<Vec<_>>(), ["cliproxy"]);
        assert_eq!(config.models[0].upstream, "cliproxy");
    }

    #[test]
    fn max_request_body_bytes_must_be_positive() {
        let config: Config = toml::from_str("max-request-body-bytes = 0").unwrap();
        assert!(
            config
                .validate()
                .unwrap_err()
                .to_string()
                .contains("max-request-body-bytes must be greater than zero")
        );
    }

    // ---- context windows ----

    /// One `OpenRouter` model with the context fields under test.
    fn kimi_toml(window: &str) -> String {
        format!(
            r#"
                [[openai-providers]]
                name = "openrouter"
                base-url = "https://openrouter.ai/api/v1"
                [[openai-providers.models]]
                name = "moonshotai/kimi-k3"
                routing-id = "kimi-k3"
                display-name = "Kimi K3"
                {window}
            "#
        )
    }

    fn route<'a>(config: &'a Config, routing_id: &str) -> &'a ModelRoute {
        config.route(routing_id).unwrap()
    }

    /// [`kimi_toml`] with the deprecated scaling on, under the declaration
    /// the old setup wrote.
    fn scaled_kimi(window: u64) -> String {
        format!(
            "declared-context-window = {CODEX_DEFAULT_CONTEXT_WINDOW}\n{}",
            kimi_toml(&format!(
                "context-window = {window}\ncontext-window-scaling = true"
            ))
        )
    }

    #[test]
    fn derived_route_inherits_window_and_scale() {
        let config = parse_and_prepare(&kimi_toml("context-window = 1000000"));
        let unscaled = route(&config, "kimi-k3");
        assert_eq!(unscaled.context_window, Some(1_000_000));
        assert!(unscaled.usage_scale.is_none());

        let config = parse_and_prepare(&scaled_kimi(1_000_000));
        let route = route(&config, "kimi-k3");
        assert!(route.context_window_scaling);
        // A real 1M-token conversation reports as the declared window, so
        // Claude Code compacts at the model's real limit.
        assert_eq!(
            route.usage_scale.unwrap().apply(1_000_000),
            CODEX_DEFAULT_CONTEXT_WINDOW
        );
    }

    #[test]
    fn scaling_is_none_when_the_windows_already_agree() {
        let config = parse_and_prepare(&scaled_kimi(CODEX_DEFAULT_CONTEXT_WINDOW));
        assert!(route(&config, "kimi-k3").usage_scale.is_none());
    }

    #[test]
    fn scaling_a_window_below_the_declared_one_leaves_the_route_unscaled() {
        // Scaling up is unsound, but a config that asks for it must still
        // serve: the service logs it and doctor judges the route unscaled.
        let config = parse_and_prepare(&scaled_kimi(125_000));
        let route = route(&config, "kimi-k3");
        assert_eq!(route.context_window, Some(125_000));
        assert!(route.usage_scale.is_none());
    }

    #[test]
    fn a_scaling_route_without_a_window_waits_for_discovery() {
        // `serve` fills these in from the host; until then the route is
        // simply unscaled rather than a config error.
        let config = parse_and_prepare(&kimi_toml("context-window-scaling = true"));
        let route = route(&config, "kimi-k3");
        assert!(route.context_window.is_none());
        assert!(route.usage_scale.is_none());
    }

    #[test]
    fn the_clients_window_is_adopted_unless_the_config_declares_one() {
        let source = kimi_toml("context-window = 1000000\ncontext-window-scaling = true");
        let scaled = |config: &Config| {
            route(config, "kimi-k3")
                .usage_scale
                .unwrap()
                .apply(1_000_000)
        };

        let mut config = parse_and_prepare(&source);
        config.adopt_client_window(EnvSetting::Settings(500_000), false);
        assert_eq!(config.declared_context_window, Some(500_000));
        assert_eq!(scaled(&config), 500_000);
        // Re-preparing (discovery does) keeps the adopted declaration.
        config.prepare().unwrap();
        assert_eq!(scaled(&config), 500_000);

        // A raised declaration the route's window does not exceed: unscaled.
        let mut config = parse_and_prepare(&source);
        config.adopt_client_window(EnvSetting::Environment(1_000_000), false);
        assert!(route(&config, "kimi-k3").usage_scale.is_none());

        // Nothing resolved: Claude Code's own default, 1M (so unscaled here),
        // or 200K under its opt-out. It stays through a re-prepare.
        let undeclared = |opted_out| {
            let mut config = parse_and_prepare(&source);
            config.adopt_client_window(EnvSetting::Unresolved, opted_out);
            config.prepare().unwrap();
            config
        };
        assert!(route(&undeclared(false), "kimi-k3").usage_scale.is_none());
        assert_eq!(scaled(&undeclared(true)), 200_000);

        let mut config = parse_and_prepare(&scaled_kimi(1_000_000));
        config.adopt_client_window(EnvSetting::Settings(500_000), false);
        assert_eq!(scaled(&config), CODEX_DEFAULT_CONTEXT_WINDOW);
    }

    #[test]
    fn overflow_translation_is_armed_for_built_in_models_only() {
        use crate::overflow::OverflowDialect;
        let config = parse_and_prepare(&format!(
            "{}[grok]\nenabled = true\n[muse]\nenabled = true\n[gemini]\nenabled = true\n",
            kimi_toml("")
        ));
        let dialect = |routing_id: &str| overflow_dialect(route(&config, routing_id));
        assert_eq!(dialect("gpt-5.6-sol"), Some(OverflowDialect::Codex));
        assert_eq!(dialect("grok-4.5"), Some(OverflowDialect::Xai));
        assert_eq!(dialect("muse-wonder-1.0"), Some(OverflowDialect::Meta));
        assert_eq!(dialect("muse-wonder-full-1.0"), Some(OverflowDialect::Meta));
        assert_eq!(dialect("gemini-4-argon"), Some(OverflowDialect::Gemini));
        assert_eq!(dialect("gemini-4-carbon"), Some(OverflowDialect::Gemini));
        assert_eq!(dialect("kimi-k3"), None);
        // A hand-written route inherits the family but not the verified backend.
        let hand_written = parse_and_prepare(
            "[[models]]\nrouting-id = \"a\"\nupstream-model = \"m\"\ndisplay-name = \"A\"\n\n\
             [[models]]\nrouting-id = \"b\"\nupstream-model = \"m2\"\ndisplay-name = \"B\"\nfamily = \"grok\"\n",
        );
        assert_eq!(overflow_dialect(&hand_written.models[0]), None);
        assert_eq!(overflow_dialect(&hand_written.models[1]), None);
        // A pinned effort suffix still names the built-in model.
        let pinned = parse_and_prepare(
            "[[models]]\nrouting-id = \"g\"\nupstream-model = \"grok-4.5(low)\"\n\
             display-name = \"G\"\nfamily = \"grok\"\n",
        );
        assert_eq!(
            overflow_dialect(&pinned.models[0]),
            Some(OverflowDialect::Xai)
        );
    }

    #[test]
    fn windows_must_be_positive() {
        assert!(prepare_error(&kimi_toml("context-window = 0")).contains("greater than zero"));
        assert!(prepare_error("declared-context-window = 0").contains("must be greater than zero"));
    }

    // ---- Grok family (optional) ----

    #[test]
    fn grok_routes_exist_only_when_enabled_and_survive_a_hand_written_models_block() {
        for source in ["", "[grok]\nenabled = false\n"] {
            let config = parse_and_prepare(source);
            assert!(
                !config
                    .effective_models()
                    .any(|r| r.family == ModelFamily::Grok),
                "{source:?}"
            );
        }
        let config = parse_and_prepare(
            "[[models]]\nrouting-id = \"mine\"\nupstream-model = \"m\"\ndisplay-name = \"M\"\n\n[grok]\nenabled = true\n",
        );
        assert_eq!(config.models.len(), 1);
        for (model, _) in GROK_MODELS {
            let route = route(&config, model);
            assert_eq!(route.family, ModelFamily::Grok);
            assert_eq!(route.upstream_model, model);
        }
    }

    #[test]
    fn grok_scaling_follows_the_flag() {
        let config = parse_and_prepare("[grok]\nenabled = true\n");
        assert!(route(&config, "grok-4.5").usage_scale.is_none());

        let config = parse_and_prepare(
            "declared-context-window = 258400\n[grok]\nenabled = true\ncontext-window-scaling = \
             true\n",
        );
        let route = route(&config, "grok-4.5");
        let scale = route.usage_scale.expect("grok-4.5 unscaled");
        // A full real window reports as the declared one.
        assert_eq!(
            scale.apply(route.context_window.unwrap()),
            CODEX_DEFAULT_CONTEXT_WINDOW
        );
    }

    // ---- family field ----

    #[test]
    fn family_defaults_to_gpt_and_is_readable_from_toml() {
        let config = parse_and_prepare(
            "[[models]]\nrouting-id = \"a\"\nupstream-model = \"m\"\ndisplay-name = \"A\"\n\n\
             [[models]]\nrouting-id = \"b\"\nupstream-model = \"m2\"\ndisplay-name = \"B\"\nfamily = \"grok\"\n",
        );
        assert_eq!(config.models[0].family, ModelFamily::Gpt);
        assert_eq!(config.models[1].family, ModelFamily::Grok);
    }

    #[test]
    fn generated_routes_carry_their_family() {
        let config = parse_and_prepare(
            "[grok]\nenabled = true\n\n[[openai-providers]]\nname = \"p\"\nbase-url = \"https://example.test/v1\"\n\n\
             [[openai-providers.models]]\nname = \"vendor/model\"\nrouting-id = \"kimi\"\ndisplay-name = \"Kimi\"\n",
        );
        let family = |routing_id: &str| {
            config
                .effective_models()
                .find(|route| route.routing_id == routing_id)
                .unwrap()
                .family
        };
        assert_eq!(family("gpt-5.6-sol"), ModelFamily::Gpt);
        assert_eq!(family("grok-4.5"), ModelFamily::Grok);
        assert_eq!(family("kimi"), ModelFamily::OpenAiCompat);
    }

    // ---- Muse family (optional) ----

    #[test]
    fn muse_routes_exist_only_when_enabled_and_survive_a_hand_written_models_block() {
        for source in ["", "[muse]\nenabled = false\n", "[grok]\nenabled = true\n"] {
            let config = parse_and_prepare(source);
            assert!(
                !config
                    .effective_models()
                    .any(|r| r.family == ModelFamily::Muse),
                "{source:?}"
            );
        }
        let config = parse_and_prepare(
            "[[models]]\nrouting-id = \"mine\"\nupstream-model = \"m\"\ndisplay-name = \"M\"\n\n[muse]\nenabled = true\n",
        );
        assert_eq!(config.models.len(), 1);
        for (model, display_name) in MUSE_MODELS {
            let route = route(&config, model);
            assert_eq!(route.family, ModelFamily::Muse);
            assert_eq!(route.upstream_model, model);
            assert_eq!(route.display_name, display_name);
            assert_eq!(route.context_window, Some(MUSE_CONTEXT_WINDOW));
            assert!(!route.context_window_scaling);
            assert!(route.usage_scale.is_none());
        }
        // Both families at once, each with its own routes.
        let both = parse_and_prepare("[grok]\nenabled = true\n[muse]\nenabled = true\n");
        assert_eq!(
            both.generated_models.len(),
            GROK_MODELS.len() + MUSE_MODELS.len() + SHIPPED_GPT_ROUTES.len()
        );
    }

    #[test]
    fn muse_family_is_readable_from_toml_and_carried_by_generated_routes() {
        let config = parse_and_prepare(
            "[muse]\nenabled = true\n\n[[models]]\nrouting-id = \"b\"\nupstream-model = \"m2\"\n\
             display-name = \"B\"\nfamily = \"muse\"\n",
        );
        assert_eq!(config.models[0].family, ModelFamily::Muse);
        assert_eq!(route(&config, "muse-wonder-1.0").family, ModelFamily::Muse);
        assert_eq!(ModelFamily::Muse.as_str(), "muse");
    }

    #[test]
    fn only_grok_and_gemini_take_effort_in_the_model_id() {
        for (family, suffix) in [
            (ModelFamily::Gpt, false),
            (ModelFamily::Grok, true),
            (ModelFamily::Muse, false),
            (ModelFamily::Gemini, true),
            (ModelFamily::OpenAiCompat, false),
        ] {
            assert_eq!(family.effort_via_model_suffix(), suffix, "{family:?}");
        }
    }

    #[test]
    fn built_in_muse_routes_never_name_a_contributor_model() {
        for (model, _) in MUSE_MODELS {
            assert!(!is_muse_contributor_model(model), "{model}");
            assert!(names_muse_model(model), "{model}");
        }
    }

    #[test]
    fn the_contributor_predicate_sees_through_effort_prefix_and_case() {
        for model in [
            "muse-wonder-1.0-contributor",
            "muse-wonder-full-1.0-contributor",
            "muse-spark-1.3-contributor",
            "muse-wonder-1.0-contributor(high)",
            "meta/muse-wonder-1.0-contributor",
            "Muse-Wonder-1.0-CONTRIBUTOR",
        ] {
            assert!(is_muse_contributor_model(model), "{model}");
        }
        for model in [
            "muse-wonder-1.0",
            "muse-wonder-1.0(max)",
            "muse-wonder-contributor-edition-1.0",
            "gpt-6-astra",
        ] {
            assert!(!is_muse_contributor_model(model), "{model}");
        }
    }

    #[test]
    fn a_contributor_route_fails_to_load_in_standard_mode_whatever_family_it_declares() {
        for family in ["muse", "gpt", "grok"] {
            for upstream in [
                "muse-wonder-1.0-contributor",
                "muse-wonder-full-1.0-contributor(low)",
                "renamed-1.0-contributor",
            ] {
                let source = format!(
                    "[muse]\nenabled = true\n[[models]]\nrouting-id = \"m\"\n\
                     upstream-model = \"{upstream}\"\ndisplay-name = \"M\"\n\
                     family = \"{family}\"\n"
                );
                let error = prepare_error(&source);
                assert!(
                    error.contains("Contributor-mode model"),
                    "{family} {upstream}: {error}"
                );
            }
        }
        // With Muse off, a Muse-named route fails on its family, and nothing
        // else names Meta's models: the child serves none then.
        let error = prepare_error(
            "[[models]]\nrouting-id = \"m\"\nupstream-model = \"muse-wonder-1.0-contributor\"\n\
             display-name = \"M\"\n",
        );
        assert!(error.contains("family = \"muse\""), "{error}");
        let renamed = "[[models]]\nrouting-id = \"m\"\nupstream-model = \
                       \"renamed-1.0-contributor\"\ndisplay-name = \"M\"\n";
        parse_and_prepare(renamed);
        // An external instance may serve Meta with Muse off, so it keeps
        // the guard.
        let error = prepare_error(&format!("{EXTERNAL_UPSTREAM}{renamed}"));
        assert!(error.contains("Contributor-mode model"), "{error}");
        // Through `Config::load`, the path `serve` and `login` take.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[muse]\nenabled = true\n\n[[models]]\nrouting-id = \"m\"\n\
             upstream-model = \"muse-wonder-1.0-contributor\"\ndisplay-name = \"M\"\n\
             family = \"muse\"\n",
        )
        .unwrap();
        let error = format!("{:#}", Config::load(&path).unwrap_err());
        assert!(error.contains("Contributor-mode model"), "{error}");
    }

    #[test]
    fn contributor_mode_moves_the_built_in_muse_routes_to_their_contributor_ids() {
        let config = parse_and_prepare("[muse]\nenabled = true\ncontributor = true\n");
        assert_eq!(config.muse.mode(), MuseMode::Contributor);
        for (model, display_name) in MUSE_MODELS {
            let route = route(&config, model);
            assert_eq!(route.upstream_model, format!("{model}-contributor"));
            assert_eq!(route.display_name, display_name);
            assert_eq!(route.family, ModelFamily::Muse);
            assert_eq!(route.context_window, Some(MUSE_CONTEXT_WINDOW));
            assert_eq!(
                overflow_dialect(route),
                Some(crate::overflow::OverflowDialect::Meta)
            );
        }
        // Switching back restores the plain IDs; `contributor` alone is inert.
        let config = parse_and_prepare("[muse]\nenabled = true\ncontributor = false\n");
        assert_eq!(config.muse.mode(), MuseMode::Standard);
        assert_eq!(
            route(&config, "muse-wonder-1.0").upstream_model,
            "muse-wonder-1.0"
        );
        let config = parse_and_prepare("[muse]\ncontributor = true\n");
        assert_eq!(config.muse.mode(), MuseMode::Off);
        assert!(
            !config
                .effective_models()
                .any(|r| r.family == ModelFamily::Muse)
        );
        assert!(names_muse_wonder_full(
            "muse-wonder-full-1.0-contributor(high)"
        ));
        assert!(!names_muse_wonder_full("muse-wonder-1.0-contributor"));
    }

    #[test]
    fn contributor_mode_accepts_contributor_ids_on_muse_routes_and_nothing_else() {
        let contributor = "[muse]\nenabled = true\ncontributor = true\n";
        let route = |upstream: &str, family: &str| {
            format!(
                "{contributor}[[models]]\nrouting-id = \"m\"\nupstream-model = \"{upstream}\"\n\
                 display-name = \"M\"\nfamily = \"{family}\"\n"
            )
        };
        let config = parse_and_prepare(&route("muse-wonder-1.0-contributor(high)", "muse"));
        assert_eq!(
            config.models[0].upstream_model,
            "muse-wonder-1.0-contributor(high)"
        );
        // A plain ID would pair the header with a shape Muse Code never sends.
        let error = prepare_error(&route("muse-wonder-1.0", "muse"));
        assert!(error.contains("route to the -contributor ID"), "{error}");
        // Other families never carry a Contributor ID.
        for family in ["gpt", "grok"] {
            let error = prepare_error(&route("renamed-1.0-contributor", family));
            assert!(
                error.contains("Contributor-mode model"),
                "{family}: {error}"
            );
        }
        // Nor does an openai-compat provider: the header rides the Meta login.
        let error = prepare_error(&format!(
            "{contributor}[[openai-providers]]\nname = \"meta\"\n\
             base-url = \"https://api.example.com/v1\"\n[[openai-providers.models]]\n\
             name = \"muse-wonder-1.0-contributor\"\nrouting-id = \"w\"\ndisplay-name = \"W\"\n"
        ));
        assert!(error.contains("Contributor-mode model"), "{error}");
    }

    #[test]
    fn compaction_forces_text_only_on_codex_native_gpt_and_on_grok() {
        let forced = |upstream_model: &str, family| {
            forces_text_on_compaction(&ModelRoute {
                upstream_model: upstream_model.to_string(),
                family,
                ..ModelRoute::default()
            })
        };
        assert!(forced("gpt-6-astra", ModelFamily::Gpt));
        assert!(forced("gpt-6.1-sol(high)", ModelFamily::Gpt));
        assert!(!forced("kimi-k3", ModelFamily::Gpt));
        assert!(!forced("openai-compat--kimi-k3", ModelFamily::OpenAiCompat));
        assert!(!forced("gpt-6-astra", ModelFamily::OpenAiCompat));
        assert!(forced("grok-4.7", ModelFamily::Grok));
        assert!(forced("grok-4.20-x", ModelFamily::Grok));
        assert!(!forced("muse-wonder-1.0", ModelFamily::Muse));
    }

    #[test]
    fn a_route_to_a_muse_model_must_declare_the_muse_family() {
        for family in ["", "family = \"gpt\"\n", "family = \"grok\"\n"] {
            let source = format!(
                "[[models]]\nrouting-id = \"m\"\nupstream-model = \"muse-wonder-1.0(high)\"\n\
                 display-name = \"M\"\n{family}"
            );
            let error = prepare_error(&source);
            assert!(error.contains("family = \"muse\""), "{family:?}: {error}");
        }
        let muse_route = "[[models]]\nrouting-id = \"m\"\nupstream-model = \"muse-wonder-1.0(high)\"\n\
             display-name = \"M\"\nfamily = \"muse\"\n";
        parse_and_prepare(&format!("[muse]\nenabled = true\n{muse_route}"));
        // The family is the Muse switch's to turn on: `login muse` and the
        // doctor's auth check follow `[muse] enabled`.
        let error = prepare_error(muse_route);
        assert!(error.contains("[muse] is not enabled"), "{error}");
    }

    #[test]
    fn the_contributor_predicate_sees_through_the_whitespace_the_child_trims() {
        for model in [
            "muse-wonder-1.0-contributor ",
            " muse-wonder-1.0-contributor(high)",
            "muse-wonder-1.0-contributor\n",
            "\tmuse-wonder-1.0-contributor (low)",
        ] {
            assert!(is_muse_contributor_model(model), "{model:?}");
        }
        let error = prepare_error(
            "[muse]\nenabled = true\n[[models]]\nrouting-id = \"m\"\n\
             upstream-model = \"muse-wonder-1.0-contributor \"\ndisplay-name = \"M\"\n\
             family = \"muse\"\n",
        );
        assert!(error.contains("Contributor-mode model"), "{error}");
    }

    #[test]
    fn a_route_to_auto_fails_to_load_unless_meta_is_excluded() {
        // The child resolves `auto` to its newest model: with a Meta login,
        // a Muse model behind a route that is not in the Muse family.
        for upstream in ["auto", "auto(high)", " AUTO "] {
            let route = format!(
                "[[models]]\nrouting-id = \"m\"\nupstream-model = \"{upstream}\"\n\
                 display-name = \"M\"\n"
            );
            for muse in [
                "[muse]\nenabled = true\n",
                "[muse]\nenabled = true\ncontributor = true\n",
            ] {
                let error = prepare_error(&format!("{muse}{route}"));
                assert!(
                    error.contains("name the upstream model"),
                    "{upstream}: {error}"
                );
            }
            // With Muse off the managed child serves no Meta model, so a
            // route that loaded before the Muse family existed still loads.
            for muse in ["", "[muse]\nenabled = false\ncontributor = true\n"] {
                let config = parse_and_prepare(&format!("{muse}{route}"));
                assert_eq!(config.models[0].upstream_model, upstream);
            }
            // An external instance's Meta logins are its own: Muse off
            // excludes nothing there.
            for muse in ["", "[muse]\nenabled = false\n"] {
                let error = prepare_error(&format!("{muse}{EXTERNAL_UPSTREAM}{route}"));
                assert!(
                    error.contains("name the upstream model"),
                    "{upstream}: {error}"
                );
            }
        }
        // Another host's model that happens to be called auto is not this one.
        assert!(!names_auto_model("openrouter/auto"));
    }

    #[test]
    fn a_provider_contributor_model_fails_to_load_whatever_its_routing_id() {
        let source = |name: &str| {
            format!(
                "[[openai-providers]]\nname = \"meta\"\nbase-url = \"https://api.example.com/v1\"\n\
                 [[openai-providers.models]]\nname = \"{name}\"\nrouting-id = \"wonder\"\n\
                 display-name = \"Wonder\"\n"
            )
        };
        for name in [
            "muse-wonder-1.0-contributor",
            "meta/Muse-Wonder-1.0-Contributor",
        ] {
            let error = prepare_error(&source(name));
            assert!(error.contains("Contributor-mode model"), "{name}: {error}");
        }
        // Meta's pay-per-token Model API serves the plain ID in Standard mode.
        for name in ["muse-wonder-1.0", "meta/muse-wonder"] {
            parse_and_prepare(&source(name));
        }
    }

    #[test]
    fn built_in_routes_of_every_family_are_known_without_a_config() {
        for model in [
            "gpt-6-astra",
            "gpt-5.6-luna",
            "grok-4.7",
            "muse-wonder-1.0",
            "muse-wonder-full-1.0",
            "muse-wonder-1.0(high)",
            "gemini-4-argon",
            "gemini-4-carbon(low)",
            "gemini-4-neon",
            "gemini-4-hydrogen(xhigh)",
        ] {
            assert!(is_built_in_route(model), "{model}");
        }
        for model in [
            "opus",
            "kimi-k3",
            "muse-wonder-1.0-contributor",
            "gemini-3.8-flash",
            "",
        ] {
            assert!(!is_built_in_route(model), "{model}");
        }
    }

    const GEMINI_ON: &str = "[gemini]\nenabled = true\n";
    const EXTERNAL: &str =
        "[upstreams.cliproxy]\nmode = \"external\"\nbase-url = \"http://127.0.0.1:8317\"\n";

    /// A `[[model-overrides]]` entry adding the route `r` to `model`.
    fn override_route(model: &str, family: Option<&str>) -> String {
        let family = family.map_or_default(|family| format!("family = {family:?}\n"));
        format!(
            "[[model-overrides]]\nrouting-id = \"r\"\nupstream-model = {model:?}\n\
             display-name = \"R\"\n{family}\n"
        )
    }

    #[test]
    fn gemini_routes_exist_only_when_enabled_and_survive_a_hand_written_models_block() {
        for source in ["", "[gemini]\nenabled = false\n"] {
            let config = parse_and_prepare(source);
            assert!(!config.gemini.enabled);
            assert!(
                !config
                    .effective_models()
                    .any(|r| r.family == ModelFamily::Gemini),
                "{source:?}"
            );
        }
        let config = parse_and_prepare(&format!(
            "[[models]]\nrouting-id = \"mine\"\nupstream-model = \"m\"\ndisplay-name = \"M\"\n\n\
             {GEMINI_ON}"
        ));
        assert_eq!(config.models.len(), 1);
        for (model, display_name) in GEMINI_MODELS {
            let route = route(&config, model);
            assert_eq!(route.family, ModelFamily::Gemini);
            assert_eq!(route.upstream_model, model);
            assert_eq!(route.display_name, display_name);
            assert_eq!(route.context_window, Some(1_048_576));
            assert_eq!(route.usage_scale, None);
            // No twin, no forced text on compaction, no maker in the
            // identity block.
            assert!(!has_fast_tier(route));
            assert!(!forces_text_on_compaction(route));
            assert_eq!(route.family.maker(), None);
        }
        // Neon leads; Hydrogen is the one route with a free tier, and no
        // other free-tier model has a route.
        assert_eq!(
            GEMINI_MODELS.map(|(model, _)| model),
            [
                "gemini-4-neon",
                "gemini-4-argon",
                "gemini-4-carbon",
                "gemini-4-hydrogen"
            ]
        );
        for (model, free_tier, levels) in [
            ("gemini-4-argon", false, 3),
            ("gemini-4-carbon(low)", false, 3),
            ("gemini-4-neon", false, 4),
            ("gemini-4-hydrogen", true, 4),
            ("gemini-4-hydrogen(high)", true, 4),
        ] {
            assert_eq!(has_gemini_free_tier(model), free_tier, "{model}");
            let model = split_effort_suffix(model).0;
            assert_eq!(gemini_thinking_levels(model).len(), levels, "{model}");
        }
        for model in ["gemini-4-neon", "gemini-4-hydrogen"] {
            assert_eq!(gemini_thinking_levels(model).last(), Some(&"xhigh"));
        }
        for probed in [GEMINI_PROBE_MODEL, GEMINI_PROBE_FALLBACK_MODEL] {
            assert!(!has_gemini_free_tier(probed));
            assert!(config.route(probed).is_some());
        }
        assert_ne!(GEMINI_PROBE_MODEL, GEMINI_PROBE_FALLBACK_MODEL);
        assert!(config.route("gemini-3.8-flash").is_none());
        assert_eq!(ModelFamily::Gemini.as_str(), "gemini");
    }

    #[test]
    fn the_free_tier_is_allowed_only_by_its_own_setting() {
        assert!(!parse_and_prepare(GEMINI_ON).gemini.allow_free_tier);
        let allowed = parse_and_prepare(&format!("{GEMINI_ON}allow-free-tier = true\n"));
        assert!(allowed.gemini.allow_free_tier);
        assert!(format!("{:?}", allowed.gemini).contains("allow_free_tier: true"));
        // The template explains the setting and leaves it off.
        let template = Config::template();
        assert!(template.contains("# Default: false\n#allow-free-tier = true\n"));
        assert!(!parse_and_prepare(&template).gemini.allow_free_tier);
        let uncommented = template
            .replace("#[gemini]\n", "[gemini]\n")
            .replace("#allow-free-tier = true\n", "allow-free-tier = true\n");
        assert!(
            toml::from_str::<Config>(&uncommented)
                .unwrap()
                .gemini
                .allow_free_tier
        );
    }

    #[test]
    fn the_gemini_key_loads_only_while_enabled_and_never_shows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let secrets = path.with_file_name("secrets.toml");
        std::fs::write(&secrets, "[gemini]\napi-key = \"AIza-live\"\n").unwrap();

        // Off (the default) never reads the key.
        std::fs::write(&path, "").unwrap();
        assert_eq!(Config::load(&path).unwrap().gemini.api_key, None);

        std::fs::write(&path, GEMINI_ON).unwrap();
        let config = Config::load(&path).unwrap();
        assert!(config.gemini.enabled);
        assert_eq!(config.gemini.api_key.as_deref(), Some("AIza-live"));
        let shown = format!("{config:?} {:?}", config.gemini);
        assert!(!shown.contains("AIza-live"), "{shown}");
        assert!(shown.contains("<redacted>"), "{shown}");

        // A missing key loads (doctor reports it); an empty one is an error.
        std::fs::remove_file(&secrets).unwrap();
        let config = Config::load(&path).unwrap();
        assert_eq!(config.gemini.api_key, None);
        assert!(config.route("gemini-4-argon").is_some());
        for empty in ["", "  "] {
            std::fs::write(&secrets, format!("[gemini]\napi-key = {empty:?}\n")).unwrap();
            let error = Config::load(&path).unwrap_err().to_string();
            assert!(error.contains("[gemini] api-key"), "{error}");
        }
        // The key belongs in secrets.toml, and the template says so without
        // holding one.
        assert!(toml::from_str::<Config>("[gemini]\napi-key = \"AIza-inline\"\n").is_err());
        let template = Config::template();
        assert!(template.contains("#[gemini]\n# Default: false\n#enabled = true\n"));
        assert!(template.contains("#   gemini-4-argon (1048576 tokens)"));
        assert!(template.contains("secrets.toml"));
        assert!(!template.contains("AIza"));
        assert!(!parse_and_prepare(&template).gemini.enabled);
    }

    #[test]
    fn gemini_requires_the_managed_upstream() {
        let error = prepare_error(&format!("{GEMINI_ON}{EXTERNAL}"));
        assert!(
            error.contains("[gemini] enabled = true requires"),
            "{error}"
        );
        assert!(error.contains("managed"), "{error}");
        parse_and_prepare(GEMINI_ON);
    }

    #[test]
    fn a_gemini_model_needs_a_gemini_route_and_auto_waits_for_gemini_off() {
        for model in ["gemini-4-argon", "google/GEMINI-4-hydrogen(low)"] {
            for family in [None, Some("gpt")] {
                let error = prepare_error(&format!("{}{GEMINI_ON}", override_route(model, family)));
                assert!(error.contains("set family = \"gemini\""), "{error}");
            }
        }
        let error = prepare_error(&format!("{}{GEMINI_ON}", override_route("auto", None)));
        assert!(error.contains("a Gemini one included"), "{error}");
        parse_and_prepare(&override_route("auto", None));
    }

    #[test]
    fn a_gemini_family_route_needs_gemini_enabled() {
        for settings in ["", EXTERNAL] {
            let error = prepare_error(&format!(
                "{}{settings}",
                override_route("gemini-4-argon", Some("gemini"))
            ));
            assert!(error.contains("[gemini] is not enabled"), "{error}");
        }
        let config = parse_and_prepare(&format!(
            "{}{GEMINI_ON}",
            override_route("gemini-4-carbon(low)", Some("gemini"))
        ));
        assert_eq!(route(&config, "r").family, ModelFamily::Gemini);
    }

    #[test]
    fn a_gemini_route_names_a_built_in_model() {
        for model in [
            "gemini-3.8-flash",
            "google/gemini-4-argon",
            "Gemini-4-Argon",
            "gpt-6-luna",
        ] {
            let error = prepare_error(&format!(
                "{}{GEMINI_ON}",
                override_route(model, Some("gemini"))
            ));
            assert!(
                error.contains("not a built-in Gemini model")
                    && error.contains(
                        "gemini-4-neon, gemini-4-argon, gemini-4-carbon, gemini-4-hydrogen"
                    ),
                "{model}: {error}"
            );
        }
        // A hand-written route to Hydrogen is as gated as the built-in one.
        let config = parse_and_prepare(&format!(
            "{}{GEMINI_ON}",
            override_route("gemini-4-hydrogen(low)", Some("gemini"))
        ));
        assert!(has_gemini_free_tier(&route(&config, "r").upstream_model));
    }

    #[test]
    fn the_template_documents_muse_off_by_default() {
        let template = Config::template();
        assert!(template.contains("#[muse]\n# Default: false\n#enabled = true\n"));
        assert!(template.contains("Default: false\n#contributor = true\n"));
        // The commented section, uncommented, is a valid config.
        let start = template.find("#[muse]").unwrap();
        let section: String = template[start..]
            .lines()
            .take_while(|line| line.starts_with('#'))
            .filter(|line| !line.starts_with("# "))
            .map(|line| &line[1..])
            .collect::<Vec<_>>()
            .join("\n");
        let config = parse_and_prepare(&section);
        assert_eq!(config.muse.mode(), MuseMode::Contributor, "{section}");
        for (model, _) in MUSE_MODELS {
            assert!(
                template.contains(&format!("#   {model} ({MUSE_CONTEXT_WINDOW} tokens)")),
                "{model}"
            );
        }
        assert!(!template.contains("-contributor ("), "{template}");
    }

    // ---- `-fast` twins ----

    /// The `-fast` twins `config` serves, by routing ID.
    fn twins(config: &Config) -> Vec<&str> {
        config
            .effective_models()
            .filter(|route| route.tier == ServiceTier::Priority)
            .map(|route| route.routing_id.as_str())
            .collect()
    }

    #[test]
    fn every_shipped_codex_route_gets_a_twin_that_copies_it() {
        let config = parse_and_prepare("");
        assert_eq!(
            twins(&config),
            [
                "gpt-6.3-astra-fast",
                "gpt-6.2-sol-fast",
                "gpt-6.1-terra-fast",
                "gpt-6-luna-fast"
            ]
        );
        for model in SHIPPED_GPT_ROUTES {
            let base = route(&config, model);
            let twin = route(&config, &format!("{model}-fast"));
            assert_eq!(base.tier, ServiceTier::Standard, "{model}");
            assert_eq!(
                ModelRoute {
                    routing_id: model.to_string(),
                    tier: ServiceTier::Standard,
                    ..twin.clone()
                },
                *base
            );
            assert!(is_codex_native_model(model), "{model}");
        }
        // Retired models list the tier too, but get no twin, unless theirs
        // shipped: then it stays served, opt-in, outside every install's
        // routes.
        for model in ["gpt-6-sol", "gpt-5.6-sol", "gpt-5.6-luna"] {
            assert!(config.route(&format!("{model}-fast")).is_none(), "{model}");
        }
        for model in RETIRED_TWIN_MODELS {
            let id = format!("{model}-fast");
            assert!(
                config.effective_models().all(|r| r.routing_id != id),
                "{id}"
            );
            let twin = config.route(&id).expect("a retired twin stays served");
            assert_eq!(twin.tier, ServiceTier::Priority, "{id}");
            assert_eq!(twin.upstream_model, model, "{id}");
            assert!(is_retired_gpt_route(&id), "{id}");
        }
    }

    #[test]
    fn hand_written_codex_routes_get_twins_and_no_other_family_does() {
        let config = parse_and_prepare(
            "[grok]\nenabled = true\n[muse]\nenabled = true\n\n\
             [[models]]\nrouting-id = \"sol\"\nupstream-model = \"gpt-6.2-sol(high)\"\n\
             display-name = \"Sol\"\n\n\
             [[models]]\nrouting-id = \"old\"\nupstream-model = \"gpt-6.1-sol\"\n\
             display-name = \"Old\"\n\n\
             [[models]]\nrouting-id = \"elsewhere\"\nupstream-model = \"m\"\n\
             display-name = \"M\"\n\n\
             [[models]]\nrouting-id = \"g\"\nupstream-model = \"grok-4.7\"\n\
             display-name = \"G\"\nfamily = \"grok\"\n\n\
             [[openai-providers]]\nname = \"p\"\nbase-url = \"https://example.test/v1\"\n\n\
             [[openai-providers.models]]\nname = \"gpt-6.2-sol\"\nrouting-id = \"kimi\"\n\
             display-name = \"Kimi\"\n",
        );
        assert_eq!(twins(&config), ["sol-fast"]);
        let twin = route(&config, "sol-fast");
        assert_eq!(twin.upstream_model, "gpt-6.2-sol(high)");
        assert_eq!(twin.display_name, "Sol");
    }

    #[test]
    fn a_route_already_named_like_a_twin_wins() {
        let config = parse_and_prepare(
            "[[models]]\nrouting-id = \"gpt-6.1-sol\"\nupstream-model = \"gpt-6.1-sol\"\n\
             display-name = \"Sol\"\n\n\
             [[models]]\nrouting-id = \"gpt-6.1-sol-fast\"\nupstream-model = \"m\"\n\
             display-name = \"Mine\"\n\n\
             [[models]]\nrouting-id = \"gpt-6-luna\"\nupstream-model = \"gpt-6-luna\"\n\
             display-name = \"Luna\"\n\n\
             [[openai-providers]]\nname = \"p\"\nbase-url = \"https://example.test/v1\"\n\n\
             [[openai-providers.models]]\nname = \"x\"\nrouting-id = \"gpt-6-luna-fast\"\n\
             display-name = \"X\"\n",
        );
        assert_eq!(twins(&config), [] as [&str; 0]);
        assert_eq!(route(&config, "gpt-6.1-sol-fast").display_name, "Mine");
        assert_eq!(
            route(&config, "gpt-6-luna-fast").family,
            ModelFamily::OpenAiCompat
        );
    }

    #[test]
    fn managed_api_key_mode_serves_the_twins_at_the_priority_tier() {
        let config = parse_and_prepare("[gpt]\nauth = \"api-key\"\n");
        assert!(config.is_managed());
        assert_eq!(twins(&config).len(), SHIPPED_GPT_ROUTES.len());
        for model in SHIPPED_GPT_ROUTES {
            let twin = route(&config, &fast_twin_id(model));
            assert_eq!(twin.tier, ServiceTier::Priority, "{model}");
            assert_eq!(twin.upstream_model, model);
            let mut body = serde_json::json!({"model": model});
            crate::service_tier::apply(&mut body, twin.tier);
            assert_eq!(body["service_tier"], "priority", "{model}");
        }
    }

    #[test]
    fn the_tier_is_never_read_from_toml() {
        let error = toml::from_str::<Config>(
            "[[models]]\nrouting-id = \"a\"\nupstream-model = \"m\"\ndisplay-name = \"A\"\n\
             tier = \"priority\"\n",
        )
        .unwrap_err();
        assert!(error.to_string().contains("tier"), "{error}");
        let template = Config::template();
        assert!(!template.contains("fast-tier"), "{template}");
        assert!(template.contains("<routing-id>-fast twin"), "{template}");
    }

    #[test]
    fn built_in_twins_are_known_without_a_config_and_retire_with_their_base() {
        for model in SHIPPED_GPT_ROUTES {
            let twin = fast_twin_id(model);
            for id in [twin.clone(), format!("{twin}(high)")] {
                assert_eq!(FAST.base(&id), Some(model));
                assert!(is_built_in_route(&id), "{id}");
                assert!(!is_retired_gpt_route(&id), "{id}");
            }
        }
        for model in [
            "gpt-6-sol-fast",
            "gpt-6.2-astra-fast",
            "sol-fast",
            "grok-4.7-fast",
            "gpt-6.1-sol",
        ] {
            assert_eq!(FAST.base(model), None, "{model}");
        }
        for model in [
            "gpt-6-sol",
            "gpt-6-sol-fast",
            "gpt-6-sol-fast(high)",
            "gpt-6.2-astra",
            "gpt-6.2-astra-fast",
            "gpt-6.2-astra-ultrafast(high)",
            "gpt-6.1-sol",
            "gpt-6.1-sol-fast",
            "gpt-6.1-sol-ultrafast(high)",
            "gpt-6-astra",
            "gpt-6-astra-fast(high)",
            "gpt-6-astra-ultrafast",
        ] {
            assert!(is_built_in_route(model), "{model}");
            assert!(is_retired_gpt_route(model), "{model}");
        }
        for model in ["sol-fast", "grok-4.7-fast", "gpt-6.1-sol-fast-fast"] {
            assert!(!is_built_in_route(model), "{model}");
            assert!(!is_retired_gpt_route(model), "{model}");
        }
    }

    #[test]
    fn the_auto_mode_classifier_is_off_by_default_and_validated_only_when_on() {
        let defaults = Config::default().auto_mode_classifier;
        assert!(!defaults.enabled);
        assert_eq!(defaults.model, AUTO_MODE_DEFAULT_MODEL);
        assert_eq!(defaults.effort.as_deref(), Some(AUTO_MODE_DEFAULT_EFFORT));
        assert_eq!(defaults.screen(), Some(AUTO_MODE_DEFAULT_SCREEN_MODEL));
        assert_eq!(
            defaults.screen_effort.as_deref(),
            Some(AUTO_MODE_DEFAULT_EFFORT)
        );

        // Off, an unknown model is inert.
        parse_and_prepare("[auto-mode-classifier]\nmodel = \"nope\"");
        let config = parse_and_prepare(
            "[auto-mode-classifier]\nenabled = true\nmodel = \"gpt-6-luna\"\neffort = \"medium\"",
        );
        assert!(config.auto_mode_classifier.enabled);
        assert_eq!(
            config.auto_mode_classifier.effort.as_deref(),
            Some("medium")
        );
        assert_eq!(
            config.auto_mode_classifier.screen(),
            Some(AUTO_MODE_DEFAULT_SCREEN_MODEL)
        );
        assert!(toml::from_str::<Config>("[auto-mode-classifier]\nbogus = 1").is_err());

        // A model that is not a route is sent as a GPT one: never one only
        // another family's route may reach, nor a malformed ID.
        let config = parse_and_prepare(
            "[auto-mode-classifier]\nenabled = true\nmodel = \"codex-auto-review\"\n\
             screen-model = \"gpt-6-luna\"\nscreen-effort = \"low\"\n\
             screen-service-tier = \"priority\"",
        );
        let section = &config.auto_mode_classifier;
        assert_eq!(section.model, "codex-auto-review");
        assert_eq!(section.screen_model.as_deref(), Some("gpt-6-luna"));
        assert_eq!(section.screen_effort.as_deref(), Some("low"));
        assert_eq!(section.screen_service_tier.as_deref(), Some("priority"));
        for key in ["model", "screen-model"] {
            for model in [
                "auto",
                "muse-spark",
                "openai/muse-spark-contributor",
                "x-contributor",
                "grok-4.7",
                "claude-sonnet-5",
                "anthropic/Claude-opus-5-5",
                "openai-compat--kimi-k2.7",
                "codex-auto-review(low)",
                "two words",
                "",
            ] {
                if key == "screen-model" && model.is_empty() {
                    continue;
                }
                let error = prepare_error(&format!(
                    "[auto-mode-classifier]\nenabled = true\n{key} = {model:?}"
                ));
                assert!(error.contains(key), "{key} {model}: {error}");
            }
        }
        // An open-weights alias would skip its route's guards and output
        // limit: the error names the routing ID to use.
        assert!(
            prepare_error(
                "[auto-mode-classifier]\nenabled = true\nmodel = \"openai-compat--kimi-k2.7\""
            )
            .contains("\"kimi-k2.7\"")
        );
        // A Grok route is named by its routing ID.
        parse_and_prepare(
            "[grok]\nenabled = true\n[auto-mode-classifier]\nenabled = true\n\
             screen-model = \"grok-4.7\"",
        );
        // An empty screen-model turns the screen off, and its settings with it.
        let config = parse_and_prepare(
            "[auto-mode-classifier]\nenabled = true\nscreen-model = \"\"\n\
             screen-effort = \"Low\"",
        );
        assert_eq!(config.auto_mode_classifier.screen(), None);
        assert!(
            prepare_error(
                "[auto-mode-classifier]\nenabled = true\nscreen-model = \"m\"\n\
                 screen-effort = \"Low\""
            )
            .contains("screen-effort")
        );

        let template = Config::template();
        assert!(template.contains("# Experimental, off by default."));
        let start = template.find("#[auto-mode-classifier]").unwrap();
        let section: String = template[start..]
            .lines()
            .take_while(|line| line.starts_with('#'))
            .filter(|line| !line.starts_with("# "))
            .map(|line| &line[1..])
            .collect::<Vec<_>>()
            .join("\n");
        let config = parse_and_prepare(&section);
        assert!(config.auto_mode_classifier.enabled, "{section}");
    }

    /// The classifier never runs on Gemini, which nobody has evaluated as a
    /// classifier: a Gemini route is refused by name. And a model that is
    /// no route goes to the child as a GPT model would, past every route
    /// guard, so a Gemini model can't be named that way either.
    #[test]
    fn the_auto_mode_classifier_never_reaches_a_gemini_model() {
        let classifier = |settings: &str, key: &str, model: &str| {
            format!("{settings}[auto-mode-classifier]\nenabled = true\n{key} = {model:?}\n")
        };
        for key in ["model", "screen-model"] {
            // With `[gemini]` off, and on an external upstream, where no
            // Gemini route can exist.
            for settings in ["", EXTERNAL] {
                for model in [
                    "gemini-4-argon",
                    "gemini-4-carbon",
                    "gemini-4-hydrogen",
                    "google/gemini-4-argon",
                    "models/gemini-3.8-flash",
                    "Gemini-4-Argon",
                    "GEMINI-4-ARGON",
                ] {
                    let error = prepare_error(&classifier(settings, key, model));
                    assert!(
                        error.contains(key) && error.contains("only GPT models may be named"),
                        "{settings:?} {key} {model}: {error}"
                    );
                }
                // Padded, it is no model ID at all.
                for model in [" gemini-4-argon", "gemini-4-argon ", "gemini-4-argon(high)"] {
                    let error = prepare_error(&classifier(settings, key, model));
                    assert!(error.contains(key), "{settings:?} {key} {model}: {error}");
                }
            }
            // Enabled, the built-in routes are refused as Gemini routes,
            // as is a route of the user's own to one of their models.
            let own_route = format!(
                "{GEMINI_ON}[[model-overrides]]\nrouting-id = \"writer\"\nupstream-model = \
                 \"gemini-4-carbon\"\ndisplay-name = \"Writer\"\nfamily = \"gemini\"\n"
            );
            for (settings, model) in GEMINI_MODELS
                .map(|(model, _)| (GEMINI_ON, model))
                .into_iter()
                .chain([(own_route.as_str(), "writer")])
            {
                let error = prepare_error(&classifier(settings, key, model));
                assert_eq!(
                    error,
                    format!(
                        "[auto-mode-classifier] {key} {model:?} is a Gemini route, and Gemini \
                         has not been evaluated as a classifier; name a route of another \
                         family, for example \"gpt-6.1-sol\""
                    )
                );
            }
            // Off, the section is not validated; a route of another family
            // passes beside `[gemini]`.
            parse_and_prepare(&format!(
                "{GEMINI_ON}[auto-mode-classifier]\n{key} = \"gemini-4-hydrogen\"\n"
            ));
            parse_and_prepare(&classifier(GEMINI_ON, key, "gpt-6-luna"));
            // Every other spelling is still refused.
            for model in [
                "gemini-3.8-flash",
                "google/gemini-4-argon",
                "Gemini-4-Argon",
            ] {
                let error = prepare_error(&classifier(GEMINI_ON, key, model));
                assert!(
                    error.contains("only GPT models may be named"),
                    "{key} {model}: {error}"
                );
            }
        }
    }

    /// `CLIProxyAPI` answers an effort it does not know with a 400 and drops
    /// a service tier it does not know: each is a config error naming its
    /// key, on GPT and Grok routes alike, and the screen's only with a screen.
    #[test]
    fn auto_mode_classifier_efforts_and_service_tiers_are_ones_cliproxy_knows() {
        for (key, value) in [
            ("effort", "x(y)"),
            ("effort", "hgih"),
            ("screen-effort", "hgih"),
            ("service-tier", "flex"),
            ("screen-service-tier", "Priority"),
        ] {
            let error = prepare_error(&format!(
                "[auto-mode-classifier]\nenabled = true\n{key} = {value:?}"
            ));
            assert!(
                error.starts_with(&format!("[auto-mode-classifier] {key} must be")),
                "{key} {value}: {error}"
            );
        }
        for effort in CLASSIFIER_EFFORTS {
            parse_and_prepare(&format!(
                "[grok]\nenabled = true\n[auto-mode-classifier]\nenabled = true\n\
                 effort = {effort:?}\nscreen-model = \"grok-4.7\"\nscreen-effort = {effort:?}"
            ));
        }
        for tier in ["priority", "fast"] {
            parse_and_prepare(&format!(
                "[auto-mode-classifier]\nenabled = true\nservice-tier = {tier:?}\n\
                 screen-service-tier = {tier:?}"
            ));
        }
        parse_and_prepare(
            "[auto-mode-classifier]\nenabled = true\nscreen-model = \"\"\n\
             screen-effort = \"hgih\"\nscreen-service-tier = \"flex\"",
        );
    }

    // ---- `-ultrafast` twins ----

    fn ultrafast(config: &Config) -> Vec<&str> {
        config
            .opt_in_models
            .iter()
            .filter(|route| route.tier == ServiceTier::Ultrafast)
            .map(|route| route.routing_id.as_str())
            .collect()
    }

    #[test]
    fn ultrafast_twins_are_served_beside_the_routes_every_install_sets_up() {
        let config = parse_and_prepare("");
        assert_eq!(
            ultrafast(&config),
            [
                "gpt-6.2-sol-ultrafast",
                "gpt-6.2-astra-ultrafast",
                "gpt-6.1-sol-ultrafast",
                "gpt-6-astra-ultrafast"
            ]
        );
        assert!(
            config
                .effective_models()
                .all(|route| route.tier != ServiceTier::Ultrafast)
        );
        for model in ULTRAFAST_MODELS {
            let twin = route(&config, &ULTRAFAST.id(model));
            assert_eq!(
                ModelRoute {
                    routing_id: model.to_string(),
                    tier: ServiceTier::Standard,
                    ..twin.clone()
                },
                *route(&config, model)
            );
        }
        // GPT-6.3 Astra has no Ultrafast tier.
        assert!(config.route("gpt-6.3-astra-ultrafast").is_none());
        let api_key = parse_and_prepare("[gpt]\nauth = \"api-key\"\n");
        assert_eq!(ultrafast(&api_key).len(), 4);
        // The tier reaches Codex through the managed child's config.
        let external = parse_and_prepare(EXTERNAL_UPSTREAM);
        assert_eq!(ultrafast(&external), [] as [&str; 0]);
        assert!(external.route("gpt-6.2-sol-ultrafast").is_none());
    }

    #[test]
    fn ultrafast_twins_follow_hand_written_routes_and_yield_their_ids() {
        let config = parse_and_prepare(
            "[[models]]\nrouting-id = \"sol\"\nupstream-model = \"gpt-6.2-sol(high)\"\n\
             display-name = \"Sol\"\n\n\
             [[models]]\nrouting-id = \"terra\"\nupstream-model = \"gpt-6.1-terra\"\n\
             display-name = \"Terra\"\n\n\
             [[models]]\nrouting-id = \"gpt-6.2-astra\"\nupstream-model = \"gpt-6.2-astra\"\n\
             display-name = \"Astra\"\n\n\
             [[models]]\nrouting-id = \"gpt-6.2-astra-ultrafast\"\nupstream-model = \"m\"\n\
             display-name = \"Mine\"\n",
        );
        assert_eq!(ultrafast(&config), ["sol-ultrafast"]);
        assert_eq!(
            route(&config, "sol-ultrafast").upstream_model,
            "gpt-6.2-sol(high)"
        );
        assert_eq!(
            route(&config, "gpt-6.2-astra-ultrafast").display_name,
            "Mine"
        );
    }

    #[test]
    fn ultrafast_twin_ids_are_built_in_without_a_config() {
        for model in ULTRAFAST_MODELS {
            let twin = ULTRAFAST.id(model);
            for id in [twin.clone(), format!("{twin}(high)")] {
                assert_eq!(ULTRAFAST.base(&id), Some(model));
                assert!(is_built_in_route(&id), "{id}");
                assert!(!is_retired_gpt_route(&id), "{id}");
                assert_eq!(FAST.base(&id), None, "{id}");
            }
        }
        for id in [
            "gpt-6.3-astra-ultrafast",
            "gpt-6.1-terra-ultrafast",
            "gpt-6.2-astra-ultrafast",
            "gpt-6.1-sol-ultrafast",
            "gpt-6-astra-ultrafast",
            "sol-ultrafast",
            "gpt-6.2-sol-fast",
        ] {
            assert_eq!(ULTRAFAST.base(id), None, "{id}");
        }
        assert!(is_retired_gpt_route("gpt-6-sol-ultrafast"));
        assert!(is_retired_gpt_route("gpt-6.2-astra-ultrafast"));
        assert!(is_retired_gpt_route("gpt-6.1-sol-ultrafast"));
        assert!(is_retired_gpt_route("gpt-6-astra-ultrafast"));
    }

    /// The routing IDs a prepared config serves, in order.
    fn route_ids(config: &Config) -> Vec<&str> {
        config
            .effective_models()
            .map(|route| route.routing_id.as_str())
            .collect()
    }

    #[test]
    fn model_overrides_change_only_the_fields_they_set() {
        let defaults = parse_and_prepare("");
        let config = parse_and_prepare(
            "[[model-overrides]]\nrouting-id = \"gpt-6.2-sol\"\ndisplay-name = \"Sol\"\n",
        );
        assert!(!config.legacy_models_block);
        assert_eq!(route_ids(&config), route_ids(&defaults));
        assert_eq!(
            route(&config, "gpt-6.2-sol"),
            &ModelRoute {
                display_name: "Sol".to_string(),
                ..route(&defaults, "gpt-6.2-sol").clone()
            }
        );
        // The -fast twin is built from the overridden route.
        assert_eq!(route(&config, "gpt-6.2-sol-fast").display_name, "Sol");
        for id in route_ids(&defaults)
            .into_iter()
            .filter(|id| !id.starts_with("gpt-6.2-sol"))
        {
            assert_eq!(route(&config, id), route(&defaults, id), "{id}");
        }
    }

    #[test]
    fn a_model_override_can_repoint_a_built_in_route() {
        let config = parse_and_prepare(
            "[[model-overrides]]\nrouting-id = \"gpt-6.2-sol\"\nupstream-model = \"gpt-6-luna\"\n\
             context-window = 123456\n",
        );
        let sol = route(&config, "gpt-6.2-sol");
        assert_eq!(sol.upstream_model, "gpt-6-luna");
        assert_eq!(sol.context_window, Some(123_456));
        assert_eq!(sol.display_name, "GPT-6.2 Sol");
        assert_eq!(
            route(&config, "gpt-6.2-sol-fast").upstream_model,
            "gpt-6-luna"
        );
    }

    #[test]
    fn a_model_override_with_a_new_routing_id_adds_a_route() {
        let defaults = parse_and_prepare("");
        let config = parse_and_prepare(
            "[[model-overrides]]\nrouting-id = \"mine\"\nupstream-model = \"m\"\n\
             display-name = \"Mine\"\nfamily = \"grok\"\n",
        );
        for id in route_ids(&defaults) {
            assert_eq!(route(&config, id), route(&defaults, id), "{id}");
        }
        assert_eq!(
            route(&config, "mine"),
            &ModelRoute {
                routing_id: "mine".to_string(),
                upstream: CLIPROXY_UPSTREAM.to_string(),
                upstream_model: "m".to_string(),
                display_name: "Mine".to_string(),
                family: ModelFamily::Grok,
                ..ModelRoute::default()
            }
        );
    }

    #[test]
    fn a_new_model_override_needs_a_model_and_a_name() {
        for source in [
            "routing-id = \"mine\"\ndisplay-name = \"Mine\"",
            "routing-id = \"mine\"\nupstream-model = \"m\"",
        ] {
            let error = prepare_error(&format!("[[model-overrides]]\n{source}\n"));
            assert!(
                error.contains("\"mine\" names no built-in route")
                    && error.contains("needs upstream-model and display-name"),
                "{error}"
            );
        }
    }

    #[test]
    fn duplicate_model_overrides_are_rejected() {
        let error = prepare_error(
            "[[model-overrides]]\nrouting-id = \"gpt-6-luna\"\ndisplay-name = \"A\"\n\n\
             [[model-overrides]]\nrouting-id = \"gpt-6-luna\"\ndisplay-name = \"B\"\n",
        );
        assert!(
            error.contains("duplicate [[model-overrides]] routing-id: gpt-6-luna"),
            "{error}"
        );
    }

    #[test]
    fn model_overrides_reject_unknown_fields() {
        let error = toml::from_str::<Config>(
            "[[model-overrides]]\nrouting-id = \"gpt-6-luna\"\nfast-tier = true\n",
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("unknown field `fast-tier`"), "{error}");
    }

    #[test]
    fn a_legacy_models_block_still_replaces_the_built_in_routes() {
        let config = parse_and_prepare(
            "[[models]]\nrouting-id = \"gpt-6-luna\"\nupstream-model = \"gpt-6-luna\"\n\
             display-name = \"Luna\"\n",
        );
        assert!(config.legacy_models_block);
        assert_eq!(route_ids(&config), ["gpt-6-luna", "gpt-6-luna-fast"]);
        assert!(!parse_and_prepare("").legacy_models_block);
    }

    #[test]
    fn model_overrides_merge_onto_a_legacy_models_block() {
        let config = parse_and_prepare(
            "[[models]]\nrouting-id = \"gpt-6-luna\"\nupstream-model = \"gpt-6-luna\"\n\
             display-name = \"Luna\"\n\n\
             [[model-overrides]]\nrouting-id = \"gpt-6-luna\"\ndisplay-name = \"L\"\n\n\
             [[model-overrides]]\nrouting-id = \"mine\"\nupstream-model = \"m\"\n\
             display-name = \"Mine\"\n",
        );
        assert!(config.legacy_models_block);
        assert_eq!(
            route_ids(&config),
            ["gpt-6-luna", "mine", "gpt-6-luna-fast"]
        );
        assert_eq!(route(&config, "gpt-6-luna").display_name, "L");
    }

    #[test]
    fn prepare_is_idempotent_across_model_overrides() {
        let mut config: Config = toml::from_str(
            "[[models]]\nrouting-id = \"gpt-6-luna\"\nupstream-model = \"gpt-6-luna\"\n\
             display-name = \"Luna\"\n\n\
             [[model-overrides]]\nrouting-id = \"mine\"\nupstream-model = \"m\"\n\
             display-name = \"Mine\"\n",
        )
        .unwrap();
        config.prepare().unwrap();
        let first = route_ids(&config).join(",");
        config.prepare().unwrap();
        assert_eq!(route_ids(&config).join(","), first);
        assert!(config.legacy_models_block);
    }

    #[test]
    fn the_template_documents_model_overrides_only() {
        let template = Config::template();
        assert!(!template.contains("[[models]]"), "{template}");
        // The two commented examples, uncommented, parse: one override and
        // one added route.
        let start = template.find("#[[model-overrides]]").unwrap();
        let end = start + template[start..].find("\n\n").unwrap();
        let example: String = template[start..end]
            .lines()
            .map(|line| line.strip_prefix('#').unwrap_or(line))
            .collect::<Vec<_>>()
            .join("\n");
        let config = parse_and_prepare(&example);
        let defaults = parse_and_prepare("");
        assert_eq!(config.models.len(), defaults.models.len() + 1, "{example}");
        for route in &defaults.models {
            assert!(
                template.contains(&format!("#   {} ({}", route.routing_id, route.display_name)),
                "{template}"
            );
        }
    }
}
