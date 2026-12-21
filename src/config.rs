use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
    str::FromStr,
};

use serde::{Deserialize, Serialize};
use thiserror::Error;

const DEFAULT_SERVER: &str = "127.0.0.1:8080";
pub const LB_TYPE: &str = "lb";

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    #[serde(default = "default_server")]
    pub server: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub access_log: bool,
    /// Answer cross-origin browser requests. Enabled by default so a web UI on
    /// another origin can call the proxy directly; `cors = false` turns the
    /// CORS headers and preflight handling off.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub cors: bool,
    #[serde(default, skip_serializing_if = "UsageDb::is_default")]
    pub usage_db: UsageDb,
    #[serde(default, skip_serializing_if = "Injects::is_default")]
    pub injects: Injects,
    #[serde(
        default,
        rename = "apikey",
        alias = "api_key",
        skip_serializing_if = "Option::is_none"
    )]
    pub api_key: Option<String>,
    #[serde(default)]
    pub default: String,
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct UsageDb {
    setting: UsageDbSetting,
    #[serde(skip)]
    directory: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
enum UsageDbSetting {
    Enabled(bool),
    Path(PathBuf),
}

impl Default for UsageDb {
    fn default() -> Self {
        Self::from(true)
    }
}

impl From<bool> for UsageDb {
    fn from(enabled: bool) -> Self {
        Self {
            setting: UsageDbSetting::Enabled(enabled),
            directory: PathBuf::new(),
        }
    }
}

impl UsageDb {
    fn is_default(&self) -> bool {
        self.setting == UsageDbSetting::Enabled(true)
    }

    pub fn path(&self) -> Option<PathBuf> {
        match &self.setting {
            UsageDbSetting::Enabled(false) => None,
            UsageDbSetting::Enabled(true) => Some(self.directory.join("usage.db")),
            UsageDbSetting::Path(path) => Some(self.directory.join(path)),
        }
    }

    fn set_config_path(&mut self, path: &Path) {
        if self.setting != UsageDbSetting::Enabled(false) {
            self.directory = path.parent().unwrap_or(Path::new("")).to_owned();
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Injects {
    /// Inject a provider when local Codex ChatGPT credentials are available.
    pub codex: bool,
}

impl Injects {
    fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

/// A configured provider: either a real upstream or a load-balancer group.
///
/// The load-balancer variant intentionally has no address or credentials, so an
/// LB can never be sent to as if it were an upstream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderConfig {
    Upstream(UpstreamConfig),
    Lb(LbConfig),
}

/// A real upstream that requests can be sent to.
#[derive(Clone, PartialEq, Eq)]
pub struct UpstreamConfig {
    /// Protocol spoken to the upstream. Never [`Protocol::Lb`]-like.
    pub protocol: Protocol,
    pub base_url: String,
    pub extensions: Vec<UpstreamExtension>,
    pub api_key: Option<String>,
    pub tools: ProviderTools,
    /// Allowed model IDs. An empty list allows any model.
    pub models: Vec<String>,
    pub instance_id: Option<String>,
    /// Client-facing model IDs mapped to the model ID sent upstream.
    pub model_aliases: BTreeMap<String, String>,
    /// Model-card overrides keyed by client-facing model ID. There are
    /// deliberately no provider-wide overrides: every catalog field is
    /// described per model, so a provider that serves models with different
    /// limits can never advertise one blanket value. An alias key resolves to
    /// the model it points at.
    pub model_metadata: BTreeMap<String, ModelMetadata>,
}

/// An alternate protocol endpoint sharing the provider's credentials and models.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpstreamExtension {
    #[serde(rename = "type", alias = "upstream")]
    pub provider_type: Provider,
    #[serde(rename = "baseurl", alias = "base_url")]
    pub base_url: String,
}

/// Standalone tool endpoints enabled for this upstream.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderTools {
    #[serde(skip_serializing_if = "is_false")]
    pub search: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub fetch: bool,
}

impl ProviderTools {
    fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

/// Per-model catalog metadata for a single model ID in the `/models` catalog,
/// so providers that serve models with different limits can describe each one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelMetadata {
    #[serde(
        rename = "contextWindow",
        alias = "context_window",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub context_window: Option<u32>,
    #[serde(
        rename = "maxTokens",
        alias = "max_tokens",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub max_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "<[String]>::is_empty")]
    pub input: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<bool>,
}

impl ModelMetadata {
    pub fn is_empty(&self) -> bool {
        self.context_window.is_none()
            && self.max_tokens.is_none()
            && self.input.is_empty()
            && self.reasoning.is_none()
    }
}

/// A round-robin load-balancer group over existing providers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LbConfig {
    pub members: Vec<String>,
}

/// Concrete upstream protocols. There is deliberately no load-balancer variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Protocol {
    OpenAiChat,
    OpenAiResponses,
    Anthropic,
    Llmapi,
    Codex,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
pub enum Provider {
    #[serde(rename = "openai-chat", alias = "chat")]
    #[value(name = "openai-chat", alias = "chat")]
    OpenAiChat,
    #[serde(rename = "openai-responses", alias = "responses")]
    #[value(name = "openai-responses", alias = "responses")]
    OpenAiResponses,
    #[serde(rename = "anthropic", alias = "messages")]
    #[value(name = "anthropic", alias = "messages")]
    Anthropic,
    /// Relay to another llmapi server using the client's protocol.
    #[serde(rename = "llmapi")]
    #[value(name = "llmapi")]
    Llmapi,
    /// Discovered from the local Codex login; never stored as provider config.
    #[serde(rename = "codex", skip_deserializing)]
    #[value(skip)]
    Codex,
    /// Round-robin group over other providers.
    #[serde(rename = "lb")]
    #[value(name = "lb")]
    Lb,
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("read config: {0}")]
    Read(#[from] io::Error),
    #[error("write config `{path}`: {source}")]
    Write {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("parse yaml config: {0}")]
    Yaml(#[from] serde_yaml::Error),
    #[error("parse toml config: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("json config: {0}")]
    Json(#[from] serde_json::Error),
    #[error("serialize toml config: {0}")]
    TomlSerialize(#[from] toml::ser::Error),
    #[error("unsupported config extension: {0}")]
    UnsupportedExtension(String),
    #[error("unknown provider type: {0}")]
    UnknownProviderType(String),
    #[error("provider not found: {0}")]
    ProviderNotFound(String),
    #[error(
        "Codex provider is unavailable: enable injects.codex or configure a provider named codex"
    )]
    CodexInjectionDisabled,
    #[error("provider already exists: {0}")]
    ProviderAlreadyExists(String),
    #[error("default provider is not configured: {0}")]
    DefaultProviderNotFound(String),
    #[error("invalid provider name: {0}")]
    InvalidProviderName(String),
    #[error("server apikey cannot be empty")]
    EmptyServerApiKey,
    #[error("provider `{0}` has an empty apikey")]
    EmptyProviderApiKey(String),
    #[error("provider `{0}` has an empty baseurl")]
    InvalidBaseUrl(String),
    #[error("provider `{0}` requires a chat, responses or messages extension, got `{1}`")]
    InvalidExtension(String, Provider),
    #[error("provider `{0}` has multiple endpoints for `{1}`")]
    DuplicateProtocol(String, Protocol),
    #[error("provider `{0}` has an empty model alias or target")]
    InvalidModelAlias(String),
    #[error("provider `{0}` has a zero model context window or token limit")]
    InvalidModelMetadata(String),
    #[error("unterminated environment variable reference in config value")]
    UnterminatedEnvVar,
    #[error("lb provider `{0}` requires at least one member")]
    EmptyLbMembers(String),
    #[error("lb provider `{lb}` lists member `{member}` more than once")]
    DuplicateLbMember { lb: String, member: String },
    #[error("lb provider `{lb}` references unknown member `{member}`")]
    LbMemberNotFound { lb: String, member: String },
    #[error("lb provider `{0}` cannot reference itself")]
    LbSelfReference(String),
    #[error("lb provider `{lb}` cannot reference another lb `{member}`")]
    NestedLb { lb: String, member: String },
    #[error("provider `{provider}` is used by lb `{lb}`; update or remove that lb first")]
    ProviderInUse { provider: String, lb: String },
    #[error("expand environment variable {name}: {source}")]
    EnvVar {
        name: String,
        #[source]
        source: env::VarError,
    },
}

impl Default for Config {
    fn default() -> Self {
        Self {
            instance_id: None,
            server: default_server(),
            access_log: false,
            cors: true,
            usage_db: UsageDb::default(),
            injects: Injects::default(),
            api_key: None,
            default: String::new(),
            providers: BTreeMap::new(),
        }
    }
}

/// Write privately to a sibling and publish the complete file in one rename.
fn write_config(path: &Path, body: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let permissions = match fs::metadata(path) {
        Ok(metadata) => Some(metadata.permissions()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };

    // NamedTempFile creates a private file on Unix and removes it on failure.
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(body)?;
    if let Some(permissions) = permissions {
        // Keep deliberate permissions on existing files, but only after the
        // full config has been written to the private temporary file.
        temporary.as_file().set_permissions(permissions)?;
    }
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

impl Config {
    pub fn api_key(&self) -> Result<Option<String>, ConfigError> {
        let Some(configured) = &self.api_key else {
            return Ok(None);
        };
        let key = expand_env(configured.clone())?;
        if key.is_empty() {
            return Err(ConfigError::EmptyServerApiKey);
        }
        Ok(Some(key))
    }

    pub fn load(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let path = path.as_ref();
        let body = fs::read_to_string(path)?;
        Self::parse(path, &body)
    }

    pub(crate) fn parse(path: &Path, body: &str) -> Result<Self, ConfigError> {
        let mut config = match extension(path).as_deref() {
            Some("yaml" | "yml") => serde_yaml::from_str::<Self>(body)?,
            Some("toml") => toml::from_str::<Self>(body)?,
            Some("json") => serde_json::from_str::<Self>(body)?,
            Some(ext) => return Err(ConfigError::UnsupportedExtension(ext.to_string())),
            None => return Err(ConfigError::UnsupportedExtension(String::new())),
        };
        config.usage_db.set_config_path(path);
        config.normalize();
        config.validate()?;
        Ok(config)
    }

    pub fn load_for_update(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let path = path.as_ref();
        match Self::load(path) {
            Ok(config) => Ok(config),
            Err(ConfigError::Read(err)) if err.kind() == std::io::ErrorKind::NotFound => {
                let mut config = Self::default();
                config.usage_db.set_config_path(path);
                Ok(config)
            }
            Err(err) => Err(err),
        }
    }

    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), ConfigError> {
        self.validate()?;
        let path = path.as_ref();
        let body = match extension(path).as_deref() {
            Some("yaml" | "yml") => serde_yaml::to_string(self)?,
            Some("toml") => toml::to_string_pretty(self)?,
            Some("json") => serde_json::to_string_pretty(self)?,
            Some(ext) => return Err(ConfigError::UnsupportedExtension(ext.to_string())),
            None => return Err(ConfigError::UnsupportedExtension(String::new())),
        };
        write_config(path, body.as_bytes()).map_err(|source| ConfigError::Write {
            path: path.to_owned(),
            source,
        })
    }

    pub fn add_provider(
        &mut self,
        name: String,
        mut provider: ProviderConfig,
    ) -> Result<(), ConfigError> {
        validate_provider_name(&name)?;
        if self.providers.contains_key(&name) {
            return Err(ConfigError::ProviderAlreadyExists(name));
        }
        provider.normalize();
        self.providers.insert(name.clone(), provider);
        if self.default.is_empty() {
            self.default = name;
        }
        Ok(())
    }

    pub fn set_default(&mut self, name: &str) -> Result<(), ConfigError> {
        if !self.providers.contains_key(name) {
            if name != "codex" {
                return Err(ConfigError::ProviderNotFound(name.to_string()));
            }
            if !self.injects.codex {
                return Err(ConfigError::CodexInjectionDisabled);
            }
        }
        self.default = name.to_string();
        Ok(())
    }

    pub fn remove_provider(&mut self, name: &str) -> Result<(), ConfigError> {
        if !self.providers.contains_key(name) {
            return Err(ConfigError::ProviderNotFound(name.to_string()));
        }
        if let Some(lb) = self
            .providers
            .iter()
            .find_map(|(lb_name, provider)| match provider {
                ProviderConfig::Lb(lb) if lb.members.iter().any(|member| member == name) => {
                    Some(lb_name.clone())
                }
                _ => None,
            })
        {
            return Err(ConfigError::ProviderInUse {
                provider: name.to_string(),
                lb,
            });
        }
        self.providers.remove(name);
        if self.default == name {
            self.default = self.providers.keys().next().cloned().unwrap_or_default();
        }
        Ok(())
    }

    pub fn provider(&self, name: Option<&str>) -> Result<(&str, &ProviderConfig), ConfigError> {
        let name = name.unwrap_or(&self.default);
        self.providers
            .get_key_value(name)
            .map(|(name, provider)| (name.as_str(), provider))
            .ok_or_else(|| ConfigError::ProviderNotFound(name.to_string()))
    }

    /// Resolve the provider of a detected route.
    ///
    /// Provider names never contain `/`, so a multi-segment route prefix can
    /// only be an opaque client base path (Codex requests its model catalog at
    /// `/backend-api/codex/models`) and selects the default provider. A
    /// single-segment prefix must name a configured provider, so typos keep
    /// failing instead of silently hitting the default.
    pub fn route_provider(
        &self,
        provider: Option<&str>,
    ) -> Result<(&str, &ProviderConfig), ConfigError> {
        match provider {
            Some(name) if name.contains('/') => self.provider(None),
            name => self.provider(name),
        }
    }

    pub(crate) fn with_codex(mut self, available: bool) -> Self {
        if self.injects.codex && available {
            self.providers.entry("codex".into()).or_insert_with(|| {
                ProviderConfig::upstream(Protocol::Codex, crate::codex::BASE_URL, None)
            });
            if self.default.is_empty() {
                self.default = "codex".into();
            }
        }
        self
    }

    fn normalize(&mut self) {
        self.server = self.server.trim().to_string();
        self.default = self.default.trim().to_string();
        for provider in self.providers.values_mut() {
            provider.normalize();
        }
    }

    fn validate(&self) -> Result<(), ConfigError> {
        if self.api_key.as_deref() == Some("") {
            return Err(ConfigError::EmptyServerApiKey);
        }
        for name in self.providers.keys() {
            validate_provider_name(name)?;
        }
        // `codex` is only a legal default when the codex provider may be
        // injected; otherwise every request would fail to resolve a provider.
        let codex_default = self.default == "codex" && self.injects.codex;
        if !(self.providers.is_empty() && self.default.is_empty())
            && !codex_default
            && !self.providers.contains_key(&self.default)
        {
            return Err(ConfigError::DefaultProviderNotFound(self.default.clone()));
        }
        for (name, provider) in &self.providers {
            provider.validate(name, &self.providers)?;
        }
        Ok(())
    }
}

impl ProviderConfig {
    pub fn upstream(
        protocol: Protocol,
        base_url: impl Into<String>,
        api_key: Option<String>,
    ) -> Self {
        Self::Upstream(UpstreamConfig {
            protocol,
            base_url: base_url.into(),
            api_key,
            models: Vec::new(),
            instance_id: None,
            ..UpstreamConfig::default()
        })
    }

    pub fn lb(members: Vec<String>) -> Self {
        Self::Lb(LbConfig { members })
    }

    pub fn protocol(&self) -> Option<Protocol> {
        match self {
            Self::Upstream(upstream) => Some(upstream.protocol),
            Self::Lb(_) => None,
        }
    }

    pub fn as_upstream(&self) -> Option<&UpstreamConfig> {
        match self {
            Self::Upstream(upstream) => Some(upstream),
            Self::Lb(_) => None,
        }
    }

    pub fn as_upstream_mut(&mut self) -> Option<&mut UpstreamConfig> {
        match self {
            Self::Upstream(upstream) => Some(upstream),
            Self::Lb(_) => None,
        }
    }

    pub fn as_lb(&self) -> Option<&LbConfig> {
        match self {
            Self::Lb(lb) => Some(lb),
            Self::Upstream(_) => None,
        }
    }

    pub fn api_key(&self) -> Result<Option<String>, ConfigError> {
        match self {
            Self::Upstream(upstream) => upstream.api_key(),
            Self::Lb(_) => Ok(None),
        }
    }

    fn normalize(&mut self) {
        match self {
            Self::Upstream(upstream) => upstream.normalize(),
            Self::Lb(lb) => {
                for member in &mut lb.members {
                    *member = member.trim().to_string();
                }
            }
        }
    }

    fn validate(
        &self,
        name: &str,
        providers: &BTreeMap<String, ProviderConfig>,
    ) -> Result<(), ConfigError> {
        match self {
            Self::Upstream(upstream) => upstream.validate(name)?,
            Self::Lb(lb) => {
                if lb.members.is_empty() {
                    return Err(ConfigError::EmptyLbMembers(name.to_string()));
                }
                let mut seen = BTreeSet::new();
                for member in &lb.members {
                    validate_provider_name(member)?;
                    if member == name {
                        return Err(ConfigError::LbSelfReference(name.to_string()));
                    }
                    if !seen.insert(member.clone()) {
                        return Err(ConfigError::DuplicateLbMember {
                            lb: name.to_string(),
                            member: member.clone(),
                        });
                    }
                    match providers.get(member) {
                        Some(ProviderConfig::Lb(_)) => {
                            return Err(ConfigError::NestedLb {
                                lb: name.to_string(),
                                member: member.clone(),
                            });
                        }
                        Some(ProviderConfig::Upstream(_)) => {}
                        None if member == "codex" => {}
                        None => {
                            return Err(ConfigError::LbMemberNotFound {
                                lb: name.to_string(),
                                member: member.clone(),
                            });
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

/// Placeholder for credentials in `Debug` output.
const REDACTED: &str = "<redacted>";

impl std::fmt::Debug for Config {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Config")
            .field("instance_id", &self.instance_id)
            .field("server", &self.server)
            .field("access_log", &self.access_log)
            .field("cors", &self.cors)
            .field("usage_db", &self.usage_db)
            .field("injects", &self.injects)
            .field("api_key", &self.api_key.as_ref().map(|_| REDACTED))
            .field("default", &self.default)
            .field("providers", &self.providers)
            .finish()
    }
}

impl std::fmt::Debug for UpstreamConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("UpstreamConfig")
            .field("protocol", &self.protocol)
            .field("base_url", &self.base_url)
            .field("extensions", &self.extensions)
            .field("api_key", &self.api_key.as_ref().map(|_| REDACTED))
            .field("tools", &self.tools)
            .field("models", &self.models)
            .field("instance_id", &self.instance_id)
            .field("model_aliases", &self.model_aliases)
            .field("model_metadata", &self.model_metadata)
            .finish()
    }
}

impl Default for UpstreamConfig {
    fn default() -> Self {
        Self {
            protocol: Protocol::OpenAiChat,
            base_url: String::new(),
            extensions: Vec::new(),
            api_key: None,
            tools: ProviderTools::default(),
            models: Vec::new(),
            instance_id: None,
            model_aliases: BTreeMap::new(),
            model_metadata: BTreeMap::new(),
        }
    }
}

impl UpstreamConfig {
    fn validate(&self, name: &str) -> Result<(), ConfigError> {
        // The exact URL shape is up to the upstream (the CLI accepts unusual
        // ones so they can be inspected and redacted); only an empty address is
        // certainly unusable.
        if self.base_url.trim().is_empty() {
            return Err(ConfigError::InvalidBaseUrl(name.to_string()));
        }
        for (index, extension) in self.extensions.iter().enumerate() {
            let kind = extension.provider_type;
            let Some(
                protocol @ (Protocol::OpenAiChat | Protocol::OpenAiResponses | Protocol::Anthropic),
            ) = kind.protocol()
            else {
                return Err(ConfigError::InvalidExtension(name.to_string(), kind));
            };
            if self.protocol == protocol
                || self.extensions[..index]
                    .iter()
                    .any(|other| other.provider_type == kind)
            {
                return Err(ConfigError::DuplicateProtocol(name.to_string(), protocol));
            }
            if extension.base_url.trim().is_empty() {
                return Err(ConfigError::InvalidBaseUrl(format!(
                    "{name}.extensions[{index}]"
                )));
            }
        }
        if let Some(key) = self.api_key.as_deref() {
            if key.trim().is_empty() {
                return Err(ConfigError::EmptyProviderApiKey(name.to_string()));
            }
            // Surface a malformed `${VAR` reference now instead of sending the
            // literal text upstream as if it were a credential. An unset
            // variable is not an error here: it may be provided at serve time.
            validate_env_syntax(key)?;
        }
        for (alias, target) in &self.model_aliases {
            if alias.is_empty() || target.is_empty() {
                return Err(ConfigError::InvalidModelAlias(name.to_string()));
            }
        }
        if self.models.iter().any(|model| model.is_empty()) {
            return Err(ConfigError::InvalidModelMetadata(name.to_string()));
        }
        for (model, metadata) in &self.model_metadata {
            if model.is_empty() || metadata.input.iter().any(|input| input.is_empty()) {
                return Err(ConfigError::InvalidModelMetadata(name.to_string()));
            }
            let context_window = metadata.context_window;
            let max_tokens = metadata.max_tokens;
            if context_window == Some(0) || max_tokens == Some(0) {
                return Err(ConfigError::InvalidModelMetadata(name.to_string()));
            }
            if let (Some(context_window), Some(max_tokens)) = (context_window, max_tokens)
                && max_tokens > context_window
            {
                return Err(ConfigError::InvalidModelMetadata(name.to_string()));
            }
        }
        Ok(())
    }

    pub(crate) fn allows_model(&self, model: &str) -> bool {
        self.models.is_empty()
            || self.models.iter().any(|allowed| allowed == model)
            || self.models.iter().any(|allowed| allowed == self.resolve_model(model))
            // A configured alias is an explicit opt-in even when the allow-list
            // names neither the alias nor the model it resolves to.
            || self.model_aliases.contains_key(model)
    }

    /// Map a client-facing model alias to the ID sent upstream.
    pub(crate) fn resolve_model<'a>(&'a self, model: &'a str) -> &'a str {
        self.model_aliases.get(model).map_or(model, String::as_str)
    }

    pub fn api_key(&self) -> Result<Option<String>, ConfigError> {
        self.api_key.clone().map(expand_env).transpose()
    }

    fn normalize(&mut self) {
        self.base_url = self.base_url.trim().trim_end_matches('/').to_string();
        for extension in &mut self.extensions {
            extension.base_url = extension.base_url.trim().trim_end_matches('/').to_string();
        }
        for model in &mut self.models {
            *model = model.trim().to_string();
        }
        let aliases = std::mem::take(&mut self.model_aliases);
        self.model_aliases = aliases
            .into_iter()
            .map(|(alias, target)| (alias.trim().to_string(), target.trim().to_string()))
            .collect();
        let metadata = std::mem::take(&mut self.model_metadata);
        self.model_metadata = metadata
            .into_iter()
            .map(|(model, mut metadata)| {
                metadata.input = trimmed(metadata.input);
                (model.trim().to_string(), metadata)
            })
            .collect();
    }
}

fn trimmed(values: Vec<String>) -> Vec<String> {
    values
        .into_iter()
        .map(|value| value.trim().to_string())
        .collect()
}

impl Provider {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiChat => "openai-chat",
            Self::OpenAiResponses => "openai-responses",
            Self::Anthropic => "anthropic",
            Self::Llmapi => "llmapi",
            Self::Codex => "codex",
            Self::Lb => LB_TYPE,
        }
    }

    /// Protocol used to talk to a real upstream; `None` for the lb type.
    pub const fn protocol(self) -> Option<Protocol> {
        match self {
            Self::OpenAiChat => Some(Protocol::OpenAiChat),
            Self::OpenAiResponses => Some(Protocol::OpenAiResponses),
            Self::Anthropic => Some(Protocol::Anthropic),
            Self::Llmapi => Some(Protocol::Llmapi),
            Self::Codex => Some(Protocol::Codex),
            Self::Lb => None,
        }
    }
}

impl Protocol {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiChat => "openai-chat",
            Self::OpenAiResponses => "openai-responses",
            Self::Anthropic => "anthropic",
            Self::Llmapi => "llmapi",
            Self::Codex => "codex",
        }
    }

    const fn from_provider(provider: Provider) -> Option<Self> {
        provider.protocol()
    }
}

impl std::fmt::Display for Provider {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl std::fmt::Display for Protocol {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for Provider {
    type Err = ConfigError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "openai-chat" | "chat" => Ok(Self::OpenAiChat),
            "openai-responses" | "responses" => Ok(Self::OpenAiResponses),
            "anthropic" | "messages" => Ok(Self::Anthropic),
            "llmapi" => Ok(Self::Llmapi),
            LB_TYPE => Ok(Self::Lb),
            other => Err(ConfigError::UnknownProviderType(other.to_string())),
        }
    }
}

/// Keep "field is absent" distinct from "field is present with a null value" so
/// type-specific field rules can reject explicitly supplied fields, including
/// `null` in YAML/JSON.
fn deserialize_present<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// Wire form used while deserializing, then split into upstream/lb.
#[derive(Deserialize)]
struct ProviderConfigRaw {
    #[serde(rename = "type", alias = "upstream")]
    provider_type: Provider,
    #[serde(
        rename = "baseurl",
        alias = "base_url",
        default,
        deserialize_with = "deserialize_present"
    )]
    base_url: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_present")]
    extensions: Option<Option<Vec<UpstreamExtension>>>,
    #[serde(
        rename = "apikey",
        alias = "api_key",
        default,
        deserialize_with = "deserialize_present"
    )]
    api_key: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_present")]
    tools: Option<Option<ProviderTools>>,
    #[serde(default, deserialize_with = "deserialize_present")]
    models: Option<Option<Vec<String>>>,
    #[serde(default, deserialize_with = "deserialize_present")]
    members: Option<Option<Vec<String>>>,
    #[serde(default)]
    instance_id: Option<String>,
    #[serde(
        rename = "alias",
        alias = "modelAliases",
        alias = "model_aliases",
        alias = "aliases",
        default
    )]
    model_aliases: BTreeMap<String, String>,
    #[serde(
        rename = "metadata",
        alias = "modelMetadata",
        alias = "model_metadata",
        default
    )]
    model_metadata: BTreeMap<String, ModelMetadata>,
}

impl ProviderConfigRaw {
    fn into_config(self) -> Result<ProviderConfig, String> {
        // Unknown config keys are ignored on purpose (no `deny_unknown_fields`),
        // so a config that still carries the removed provider-wide catalog
        // fields loads fine and those keys simply lose their effect.
        match self.provider_type {
            Provider::Lb => {
                if self.instance_id.is_some() {
                    return Err("lb provider does not accept `instance_id`".into());
                }
                if self.base_url.is_some() {
                    return Err("lb provider does not accept `baseurl`".into());
                }
                if self.extensions.is_some() {
                    return Err("set `extensions` on individual lb members".into());
                }
                if self.api_key.is_some() {
                    return Err("lb provider does not accept `apikey`".into());
                }
                if self.tools.is_some() {
                    return Err("set `tools` on individual lb members".into());
                }
                if self.models.is_some() {
                    return Err("lb provider does not accept `models`".into());
                }
                if !self.model_aliases.is_empty() || !self.model_metadata.is_empty() {
                    return Err("lb provider does not accept model metadata".into());
                }
                let members = match self.members {
                    Some(Some(members)) => members,
                    _ => return Err("lb provider requires `members`".into()),
                };
                Ok(ProviderConfig::lb(members))
            }
            provider_type => {
                if self.members.is_some() {
                    return Err(format!(
                        "provider type `{provider_type}` does not accept `members`"
                    ));
                }
                let base_url = match self.base_url {
                    Some(Some(base_url)) => base_url,
                    _ => {
                        return Err(format!(
                            "provider type `{provider_type}` requires `baseurl`"
                        ));
                    }
                };
                let protocol = Protocol::from_provider(provider_type)
                    .ok_or_else(|| format!("unknown provider type: {provider_type}"))?;
                if self.instance_id.is_some() && protocol != Protocol::Llmapi {
                    return Err("only llmapi providers accept `instance_id`".into());
                }
                Ok(ProviderConfig::Upstream(UpstreamConfig {
                    protocol,
                    base_url,
                    extensions: self.extensions.flatten().unwrap_or_default(),
                    api_key: self.api_key.flatten(),
                    tools: self.tools.flatten().unwrap_or_default(),
                    models: self.models.flatten().unwrap_or_default(),
                    instance_id: self.instance_id,
                    model_aliases: self.model_aliases,
                    model_metadata: self.model_metadata,
                }))
            }
        }
    }
}

impl<'de> Deserialize<'de> for ProviderConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        ProviderConfigRaw::deserialize(deserializer)?
            .into_config()
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Serialize)]
struct UpstreamWire<'a> {
    #[serde(rename = "type")]
    provider_type: &'a str,
    baseurl: &'a str,
    #[serde(skip_serializing_if = "<[UpstreamExtension]>::is_empty")]
    extensions: &'a [UpstreamExtension],
    #[serde(rename = "apikey", skip_serializing_if = "Option::is_none")]
    api_key: Option<&'a str>,
    #[serde(skip_serializing_if = "ProviderTools::is_default")]
    tools: ProviderTools,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    models: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    instance_id: Option<&'a str>,
    #[serde(rename = "alias", skip_serializing_if = "BTreeMap::is_empty")]
    model_aliases: &'a BTreeMap<String, String>,
    #[serde(rename = "metadata", skip_serializing_if = "BTreeMap::is_empty")]
    model_metadata: &'a BTreeMap<String, ModelMetadata>,
}

#[derive(Serialize)]
struct LbWire<'a> {
    #[serde(rename = "type")]
    provider_type: &'a str,
    members: &'a [String],
}

impl Serialize for ProviderConfig {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::Upstream(upstream) => UpstreamWire {
                provider_type: upstream.protocol.as_str(),
                baseurl: &upstream.base_url,
                extensions: &upstream.extensions,
                api_key: upstream.api_key.as_deref(),
                tools: upstream.tools,
                models: &upstream.models,
                instance_id: upstream.instance_id.as_deref(),
                model_aliases: &upstream.model_aliases,
                model_metadata: &upstream.model_metadata,
            }
            .serialize(serializer),
            Self::Lb(lb) => LbWire {
                provider_type: LB_TYPE,
                members: &lb.members,
            }
            .serialize(serializer),
        }
    }
}

fn default_server() -> String {
    DEFAULT_SERVER.to_string()
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_true(value: &bool) -> bool {
    *value
}

fn default_true() -> bool {
    true
}

fn validate_provider_name(name: &str) -> Result<(), ConfigError> {
    if !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Ok(());
    }
    Err(ConfigError::InvalidProviderName(name.to_string()))
}

fn extension(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
}

/// Reject an unterminated `${VAR` reference without requiring the variable to
/// exist yet: secrets may only be provided when the server starts.
fn validate_env_syntax(value: &str) -> Result<(), ConfigError> {
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        let after_start = &rest[start + 2..];
        let Some(end) = after_start.find('}') else {
            return Err(ConfigError::UnterminatedEnvVar);
        };
        rest = &after_start[end + 1..];
    }
    Ok(())
}

fn expand_env(value: String) -> Result<String, ConfigError> {
    let mut output = String::with_capacity(value.len());
    let mut rest = value.as_str();
    while let Some(start) = rest.find("${") {
        output.push_str(&rest[..start]);
        let after_start = &rest[start + 2..];
        let Some(end) = after_start.find('}') else {
            return Err(ConfigError::UnterminatedEnvVar);
        };
        let name = &after_start[..end];
        let replacement = env::var(name).map_err(|source| ConfigError::EnvVar {
            name: name.to_string(),
            source,
        })?;
        output.push_str(&replacement);
        rest = &after_start[end + 1..];
    }
    output.push_str(rest);
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG_YAML: &str = r#"
default: deepseek
providers:
  deepseek:
    type: chat
    baseurl: https://xxxxxxx
    apikey: sk-xxxxxxx
  openai:
    type: responses
    baseurl: https://yyyyyyy
    apikey: sk-yyyyyyy
  anthropic:
    type: messages
    baseurl: https://zzzzzzz
    apikey: sk-zzzzzzz
"#;

    const LB_YAML: &str = r#"
default: pool
providers:
  primary:
    type: chat
    baseurl: https://primary.test/v1
    apikey: sk-primary
  secondary:
    type: responses
    baseurl: https://secondary.test/v1
    apikey: sk-secondary
  pool:
    type: lb
    members: [primary, secondary]
"#;

    #[test]
    fn parses_llmapi_relay_from_upstream_and_serializes_as_type() {
        let provider: ProviderConfig =
            toml::from_str("upstream = \"llmapi\"\nbaseurl = \"https://relay.test/pool/v1\"")
                .unwrap();
        assert_eq!(provider.protocol(), Some(Protocol::Llmapi));
        let serialized = serde_json::to_value(&provider).unwrap();
        assert_eq!(serialized["type"], "llmapi");
        assert_eq!(
            serde_json::from_value::<ProviderConfig>(serialized).unwrap(),
            provider
        );
    }

    #[test]
    fn extensions_round_trip_across_config_formats() {
        let config = Config::parse(
            Path::new("config.yaml"),
            r#"
default: deepseek
providers:
  deepseek:
    type: responses
    baseurl: https://api.deepseek.com/v1
    extensions:
      - type: messages
        baseurl: https://api.deepseek.com/anthropic/
      - type: chat
        baseurl: https://api.deepseek.com/v1
"#,
        )
        .unwrap();
        let serialized = serde_json::to_value(&config).unwrap();
        assert_eq!(
            serialized["providers"]["deepseek"]["extensions"],
            serde_json::json!([
                {"type":"anthropic","baseurl":"https://api.deepseek.com/anthropic"},
                {"type":"openai-chat","baseurl":"https://api.deepseek.com/v1"}
            ])
        );
        let saved = toml::to_string(&config).unwrap();
        assert_eq!(
            Config::parse(Path::new("config.toml"), &saved)
                .unwrap()
                .providers,
            config.providers
        );
    }

    #[test]
    fn extensions_require_distinct_client_protocols_and_nonempty_urls() {
        for extensions in [
            "[{type='openai-responses',baseurl='https://other.test'}]",
            "[{type='messages',baseurl='https://a.test'}, {type='anthropic',baseurl='https://b.test'}]",
            "[{type='llmapi',baseurl='https://relay.test'}]",
            "[{type='messages',baseurl=' '}]",
        ] {
            let body = format!(
                "default='p'\n[providers.p]\ntype='responses'\nbaseurl='https://api.test'\nextensions={extensions}"
            );
            assert!(
                Config::parse(Path::new("config.toml"), &body).is_err(),
                "{extensions}"
            );
        }
        let group =
            "type='lb'\nmembers=['p']\nextensions=[{type='messages',baseurl='https://api.test'}]";
        assert!(
            toml::from_str::<ProviderConfig>(group)
                .unwrap_err()
                .to_string()
                .contains("extensions")
        );
    }

    #[test]
    fn web_tools_round_trip_under_the_provider_and_belong_to_members() {
        let provider: ProviderConfig = toml::from_str(
            "type = 'chat'\nbaseurl = 'https://api.deepseek.com/v1'\n[tools]\nsearch = true\nfetch = true",
        ).unwrap();
        let serialized = serde_json::to_value(&provider).unwrap();
        assert_eq!(
            serialized["tools"],
            serde_json::json!({"search": true, "fetch": true})
        );
        assert_eq!(
            toml::from_str::<ProviderConfig>(&toml::to_string(&provider).unwrap()).unwrap(),
            provider
        );
        let group = "type = 'lb'\nmembers = ['deepseek']\n[tools]\nfetch = true";
        assert!(
            toml::from_str::<ProviderConfig>(group)
                .unwrap_err()
                .to_string()
                .contains("tools")
        );
    }

    #[test]
    fn upstream_models_round_trip_with_an_optional_allowlist() {
        for (configured, expected) in [
            ("", vec![]),
            ("\nmodels: []", vec![]),
            ("\nmodels: [model-a, model-b]", vec!["model-a", "model-b"]),
        ] {
            let provider: ProviderConfig = serde_yaml::from_str(&format!(
                "type: chat\nbaseurl: https://example.test{configured}"
            ))
            .unwrap();
            assert_eq!(provider.as_upstream().unwrap().models, expected);
            let serialized = serde_json::to_value(&provider).unwrap();
            assert_eq!(serialized.get("models").is_some(), !expected.is_empty());
            assert_eq!(
                serde_json::from_value::<ProviderConfig>(serialized).unwrap(),
                provider
            );
        }
    }

    #[test]
    fn codex_injection_requires_explicit_opt_in() {
        for body in ["", "injects = {}", "injects = { codex = false }"] {
            let disabled = Config::parse(Path::new("config.toml"), body).unwrap();
            assert!(!disabled.injects.codex);
            assert_eq!(disabled.clone().with_codex(true), disabled);
        }

        let enabled = Config::parse(Path::new("config.yaml"), "injects: {codex: true}").unwrap();
        assert!(enabled.injects.codex);
        assert_eq!(enabled.clone().with_codex(true).default, "codex");
        let serialized = toml::to_string(&enabled).unwrap();
        let loaded = Config::parse(Path::new("config.toml"), &serialized).unwrap();
        assert_eq!(loaded, enabled);

        let mut manual = Config::parse(Path::new("config.yaml"), CONFIG_YAML).unwrap();
        let provider = manual.providers["openai"].clone();
        manual.providers.insert("codex".into(), provider.clone());
        manual.set_default("codex").unwrap();
        assert_eq!(manual.with_codex(true).provider(None).unwrap().1, &provider);
    }

    #[test]
    fn automatic_codex_preserves_configured_providers_and_default() {
        let mut config = Config::parse(Path::new("config.yaml"), CONFIG_YAML).unwrap();
        config.injects.codex = true;
        let effective = config.clone().with_codex(true);
        assert_eq!(effective.default, "deepseek");
        assert_eq!(
            effective.providers["codex"].protocol(),
            Some(Protocol::Codex)
        );
        assert!(!config.providers.contains_key("codex"));
        assert_eq!(config.clone().with_codex(false), config);
        let mut collision = config;
        let manual = collision.providers["openai"].clone();
        collision.providers.insert("codex".into(), manual.clone());
        assert_eq!(collision.with_codex(true).providers["codex"], manual);
    }

    #[test]
    fn selecting_codex_persists_only_the_default_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let mut config = Config::default();
        config.injects.codex = true;
        config.set_default("codex").unwrap();
        config.save(&path).unwrap();
        let saved = Config::load(path).unwrap();
        assert_eq!(saved.default, "codex");
        assert!(saved.providers.is_empty());
        assert!(saved.with_codex(true).provider(None).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn config_save_starts_private_and_preserves_explicit_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings").join("config.toml");
        let mut config = Config::default();

        config.save(&path).unwrap();
        let mode = || fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode() & 0o077, 0);

        for expected in [0o400, 0o640] {
            fs::set_permissions(&path, fs::Permissions::from_mode(expected)).unwrap();
            config.server = format!("127.0.0.1:{}", expected);
            config.save(&path).unwrap();
            assert_eq!(mode(), expected);
            assert_eq!(Config::load(&path).unwrap().server, config.server);
        }
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn config_save_cleans_up_when_destination_is_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("config.json");
        fs::create_dir(&destination).unwrap();

        assert!(matches!(
            Config::default().save(&destination),
            Err(ConfigError::Write { path, .. }) if path == destination
        ));
        assert!(destination.is_dir());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn rejects_empty_baseurl_and_apikey_and_unterminated_env() {
        let empty_baseurl =
            "default: a\nproviders:\n  a:\n    type: chat\n    baseurl: \"  \"\n    apikey: sk-a\n";
        assert!(matches!(
            Config::parse(Path::new("config.yaml"), empty_baseurl),
            Err(ConfigError::InvalidBaseUrl(name)) if name == "a"
        ));

        let empty_key = "default: a\nproviders:\n  a:\n    type: chat\n    baseurl: https://a.test\n    apikey: \"\"\n";
        assert!(matches!(
            Config::parse(Path::new("config.yaml"), empty_key),
            Err(ConfigError::EmptyProviderApiKey(name)) if name == "a"
        ));

        let unterminated = "default: a\nproviders:\n  a:\n    type: chat\n    baseurl: https://a.test\n    apikey: \"${SECRET\"\n";
        assert!(matches!(
            Config::parse(Path::new("config.yaml"), unterminated),
            Err(ConfigError::UnterminatedEnvVar)
        ));
    }

    #[test]
    fn loads_config_with_an_unset_environment_variable() {
        let yaml = "default: a\nproviders:\n  a:\n    type: chat\n    baseurl: https://a.test\n    apikey: \"${LLMAPI_TEST_VAR_THAT_IS_NOT_SET}\"\n";
        let config = Config::parse(Path::new("config.yaml"), yaml).unwrap();
        assert_eq!(
            config.providers["a"]
                .as_upstream()
                .unwrap()
                .api_key
                .as_deref(),
            Some("${LLMAPI_TEST_VAR_THAT_IS_NOT_SET}")
        );
    }

    #[test]
    fn loads_per_model_catalog_metadata() {
        let yaml = r#"
default: a
providers:
  a:
    type: chat
    baseurl: https://a.test/v1
    apikey: sk-a
    metadata:
      gpt-5:
        contextWindow: 128000
        maxTokens: 16384
        input: [text, image]
        reasoning: true
      fast:
        maxTokens: 4096
"#;
        let config = Config::parse(Path::new("config.yaml"), yaml).unwrap();
        let upstream = config.providers["a"].as_upstream().unwrap();
        let gpt5 = &upstream.model_metadata["gpt-5"];
        assert_eq!(gpt5.context_window, Some(128_000));
        assert_eq!(gpt5.max_tokens, Some(16_384));
        assert_eq!(gpt5.input, ["text", "image"]);
        assert_eq!(gpt5.reasoning, Some(true));
        assert_eq!(upstream.model_metadata["fast"].max_tokens, Some(4096));
        assert_eq!(upstream.model_metadata["fast"].context_window, None);

        let serialized = serde_json::to_value(&config.providers["a"]).unwrap();
        assert_eq!(serialized["metadata"]["gpt-5"]["contextWindow"], 128_000);
        assert_eq!(serialized["metadata"]["gpt-5"]["maxTokens"], 16_384);
        assert_eq!(serialized["metadata"]["fast"]["maxTokens"], 4096);
        assert!(
            serialized["metadata"]["fast"]
                .get("contextWindow")
                .is_none()
        );

        // `modelMetadata` is accepted as an alias of the table name.
        let aliased = Config::parse(
            Path::new("config.yaml"),
            "default: a\nproviders:\n  a:\n    type: chat\n    baseurl: https://a.test/v1\n    apikey: sk-a\n    modelMetadata:\n      gpt-5:\n        maxTokens: 512\n",
        )
        .unwrap();
        let upstream = aliased.providers["a"].as_upstream().unwrap();
        assert_eq!(upstream.model_metadata["gpt-5"].max_tokens, Some(512));
    }

    #[test]
    fn rejects_invalid_per_model_catalog_metadata() {
        for body in [
            // Output limit above the context window of the same model.
            "    metadata:\n      gpt-5:\n        contextWindow: 8192\n        maxTokens: 16384\n",
            // Zero limits.
            "    metadata:\n      gpt-5:\n        maxTokens: 0\n",
            "    metadata:\n      gpt-5:\n        contextWindow: 0\n",
            // Empty model ID.
            "    metadata:\n      \"\":\n        maxTokens: 512\n",
            // Empty modality.
            "    metadata:\n      gpt-5:\n        input: [text, \"\"]\n",
        ] {
            let yaml = format!(
                "default: a\nproviders:\n  a:\n    type: chat\n    baseurl: https://a.test/v1\n    apikey: sk-a\n{body}"
            );
            assert!(
                matches!(
                    Config::parse(Path::new("config.yaml"), &yaml),
                    Err(ConfigError::InvalidModelMetadata(name)) if name == "a"
                ),
                "{body}"
            );
        }

        // A per-model card may set an output limit below its context window.
        let valid = "default: a\nproviders:\n  a:\n    type: chat\n    baseurl: https://a.test/v1\n    apikey: sk-a\n    metadata:\n      gpt-5:\n        contextWindow: 8192\n        maxTokens: 4096\n";
        assert!(Config::parse(Path::new("config.yaml"), valid).is_ok());
    }

    #[test]
    fn ignores_provider_wide_catalog_metadata() {
        // The removed provider-wide fields are ordinary unknown keys now: they
        // load without an error and lose their effect.
        for body in [
            ("contextWindow", "    contextWindow: 8192\n"),
            ("maxTokens", "    maxTokens: 1024\n"),
            ("input", "    input: [text]\n"),
            ("reasoning", "    reasoning: true\n"),
            ("unknownKey", "    whatever: 1\n"),
        ] {
            let yaml = format!(
                "default: a\nproviders:\n  a:\n    type: chat\n    baseurl: https://a.test/v1\n    apikey: sk-a\n{}",
                body.1
            );
            let config = Config::parse(Path::new("config.yaml"), &yaml)
                .unwrap_or_else(|error| panic!("{body:?} must be ignored: {error}"));
            let upstream = config.providers["a"].as_upstream().unwrap();
            assert!(upstream.model_metadata.is_empty(), "{body:?}");
            let serialized = serde_json::to_value(&config.providers["a"]).unwrap();
            assert!(serialized.get(body.0).is_none(), "{body:?}");
        }
        // Serialized providers never carry the removed fields either.
        let config = Config::parse(
            Path::new("config.yaml"),
            "default: a\nproviders:\n  a:\n    type: chat\n    baseurl: https://a.test/v1\n    apikey: sk-a\n    metadata:\n      gpt-5:\n        maxTokens: 4096\n",
        )
        .unwrap();
        let serialized = serde_json::to_value(&config.providers["a"]).unwrap();
        for field in ["contextWindow", "maxTokens", "input", "reasoning"] {
            assert!(serialized.get(field).is_none(), "{field} leaked");
        }
        assert_eq!(serialized["metadata"]["gpt-5"]["maxTokens"], 4096);
    }

    #[test]
    fn rejects_model_metadata_on_lb_providers() {
        let yaml = "default: lb\nproviders:\n  a:\n    type: chat\n    baseurl: https://a.test/v1\n  lb:\n    type: lb\n    members: [a]\n    metadata:\n      gpt-5:\n        maxTokens: 512\n";
        assert!(Config::parse(Path::new("config.yaml"), yaml).is_err());
    }

    #[test]
    fn rejects_empty_model_allow_list_and_inconsistent_token_limits() {
        let empty_model = "default: a\nproviders:\n  a:\n    type: chat\n    baseurl: https://a.test\n    apikey: sk-a\n    models:\n      - \"\"\n";
        assert!(Config::parse(Path::new("config.yaml"), empty_model).is_err());

        let inconsistent = "default: a\nproviders:\n  a:\n    type: chat\n    baseurl: https://a.test\n    apikey: sk-a\n    metadata:\n      gpt-5:\n        contextWindow: 1000\n        maxTokens: 2000\n";
        assert!(matches!(
            Config::parse(Path::new("config.yaml"), inconsistent),
            Err(ConfigError::InvalidModelMetadata(name)) if name == "a"
        ));
    }

    #[test]
    fn debug_output_redacts_credentials() {
        let config = Config::parse(Path::new("config.yaml"), CONFIG_YAML).unwrap();
        let debug = format!("{config:?}");
        assert!(!debug.contains("sk-xxxxxxx"), "{debug}");
        assert!(debug.contains("<redacted>"), "{debug}");
        assert!(debug.contains("https://xxxxxxx"), "{debug}");
    }

    #[test]
    fn cors_defaults_on_and_reads_false() {
        assert!(Config::default().cors);
        assert!(
            Config::parse(Path::new("llmapi.yaml"), CONFIG_YAML)
                .unwrap()
                .cors
        );

        // Enabled is the default, so it is not written back into a config.
        let defaults = Config::parse(Path::new("llmapi.yaml"), CONFIG_YAML).unwrap();
        assert!(
            serde_json::to_value(&defaults)
                .unwrap()
                .get("cors")
                .is_none()
        );

        let disabled = Config::parse(Path::new("llmapi.toml"), "cors = false\n").unwrap();
        assert!(!disabled.cors);
        assert_eq!(serde_json::to_value(&disabled).unwrap()["cors"], false);
    }

    #[test]
    fn access_log_defaults_off_and_reads_true() {
        assert!(!Config::default().access_log);
        assert!(
            !Config::parse(Path::new("llmapi.yaml"), CONFIG_YAML)
                .unwrap()
                .access_log
        );

        let yaml = format!("access_log: true\n{CONFIG_YAML}");
        assert!(
            Config::parse(Path::new("llmapi.yaml"), &yaml)
                .unwrap()
                .access_log
        );

        let toml = "access_log = true\n";
        assert!(
            Config::parse(Path::new("llmapi.toml"), toml)
                .unwrap()
                .access_log
        );
    }

    #[test]
    fn loads_multi_provider_yaml_and_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("llmapi.yaml");
        fs::write(&path, CONFIG_YAML).unwrap();

        let config = Config::load(path).unwrap();

        assert_eq!(config.server, DEFAULT_SERVER);
        assert_eq!(config.default, "deepseek");
        assert_eq!(config.providers.len(), 3);
        assert_eq!(
            config.providers["deepseek"].protocol(),
            Some(Protocol::OpenAiChat)
        );
        assert_eq!(
            config.providers["openai"].protocol(),
            Some(Protocol::OpenAiResponses)
        );
        assert_eq!(
            config.providers["anthropic"].protocol(),
            Some(Protocol::Anthropic)
        );
    }

    #[test]
    fn loads_model_aliases_and_catalog_metadata() {
        let yaml = r#"
default: a
providers:
  a:
    type: chat
    baseurl: https://a.test/v1
    apikey: sk-a
    alias:
      fast: upstream-fast
      smart: upstream-smart
    metadata:
      upstream-fast:
        contextWindow: 128000
        maxTokens: 4096
        input: [text, image]
        reasoning: true
"#;
        let config = Config::parse(Path::new("config.yaml"), yaml).unwrap();
        let upstream = config.providers["a"].as_upstream().unwrap();
        assert_eq!(upstream.model_aliases["fast"], "upstream-fast");
        assert_eq!(upstream.resolve_model("fast"), "upstream-fast");
        assert_eq!(upstream.resolve_model("other"), "other");
        let card = &upstream.model_metadata["upstream-fast"];
        assert_eq!(card.context_window, Some(128_000));
        assert_eq!(card.max_tokens, Some(4096));
        assert_eq!(card.input, ["text", "image"]);
        assert_eq!(card.reasoning, Some(true));

        let serialized = serde_json::to_value(&config.providers["a"]).unwrap();
        assert_eq!(serialized["alias"]["fast"], "upstream-fast");
        assert_eq!(
            serialized["metadata"]["upstream-fast"]["contextWindow"],
            128_000
        );
        assert_eq!(serialized["metadata"]["upstream-fast"]["maxTokens"], 4096);
        assert_eq!(serialized["metadata"]["upstream-fast"]["reasoning"], true);
    }

    #[test]
    fn model_allow_list_accepts_configured_aliases_and_their_targets() {
        let yaml = r#"
default: a
providers:
  a:
    type: chat
    baseurl: https://a.test/v1
    apikey: sk-a
    models: [upstream-fast]
    alias:
      fast: upstream-fast
"#;
        let config = Config::parse(Path::new("config.yaml"), yaml).unwrap();
        let upstream = config.providers["a"].as_upstream().unwrap();
        assert!(upstream.allows_model("upstream-fast"));
        assert!(upstream.allows_model("fast"));
        assert!(!upstream.allows_model("unlisted"));
    }

    #[test]
    fn rejects_empty_model_alias_and_zero_metadata() {
        let empty_alias = "default: a\nproviders:\n  a:\n    type: chat\n    baseurl: https://a.test\n    alias:\n      \"\": target\n";
        assert!(matches!(
            Config::parse(Path::new("config.yaml"), empty_alias),
            Err(ConfigError::InvalidModelAlias(name)) if name == "a"
        ));
        let zero_window = "default: a\nproviders:\n  a:\n    type: chat\n    baseurl: https://a.test\n    metadata:\n      m:\n        contextWindow: 0\n";
        assert!(matches!(
            Config::parse(Path::new("config.yaml"), zero_window),
            Err(ConfigError::InvalidModelMetadata(name)) if name == "a"
        ));
        let lb_metadata = "default: pool\nproviders:\n  primary:\n    type: chat\n    baseurl: https://a.test\n  pool:\n    type: lb\n    members: [primary]\n    metadata:\n      m:\n        reasoning: true\n";
        assert!(Config::parse(Path::new("config.yaml"), lb_metadata).is_err());
    }

    #[test]
    fn usage_database_follows_config_location_and_survives_save() {
        let dir = tempfile::tempdir().unwrap();
        for ext in ["toml", "yaml", "json"] {
            let path = dir.path().join(format!("config.{ext}"));
            let mut config = Config::load_for_update(&path).unwrap();
            assert_eq!(config.usage_db.path(), Some(dir.path().join("usage.db")));
            for setting in ["false", "true", "custom.db"] {
                let value = if setting.ends_with(".db") {
                    format!("\"{setting}\"")
                } else {
                    setting.into()
                };
                let body = match ext {
                    "toml" => format!("usage_db = {value}"),
                    "yaml" => format!("usage_db: {value}"),
                    _ => format!("{{\"usage_db\":{value}}}"),
                };
                config = Config::parse(&path, &body).unwrap();
                let expected = match setting {
                    "false" => None,
                    "true" => Some(dir.path().join("usage.db")),
                    other => Some(dir.path().join(other)),
                };
                assert_eq!(config.usage_db.path(), expected);
                config.save(&path).unwrap();
                assert_eq!(Config::load(&path).unwrap().usage_db.path(), expected);
                assert!(
                    !std::fs::read_to_string(&path)
                        .unwrap()
                        .contains(dir.path().to_str().unwrap())
                );
            }
        }
    }

    #[test]
    fn add_and_set_default_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        for extension in ["yaml", "yml", "toml", "json"] {
            let path = dir.path().join(format!("llmapi.{extension}"));
            let mut config = Config::load_for_update(&path).unwrap();
            config.api_key = Some("${LLMAPI_API_KEY}".into());
            config
                .add_provider(
                    "deepseek".into(),
                    ProviderConfig::upstream(
                        Protocol::OpenAiChat,
                        "https://api.deepseek.test/",
                        Some("sk-test".into()),
                    ),
                )
                .unwrap();
            config
                .add_provider(
                    "openai".into(),
                    ProviderConfig::upstream(
                        Protocol::OpenAiResponses,
                        "https://api.openai.test",
                        None,
                    ),
                )
                .unwrap();
            config.set_default("openai").unwrap();
            config.save(&path).unwrap();

            let loaded = Config::load(path).unwrap();
            assert_eq!(loaded.api_key.as_deref(), Some("${LLMAPI_API_KEY}"));
            assert_eq!(loaded.default, "openai");
            assert_eq!(
                loaded.providers["deepseek"].as_upstream().unwrap().base_url,
                "https://api.deepseek.test"
            );
        }
    }

    #[test]
    fn lb_config_round_trips_in_every_format_and_preserves_order() {
        let dir = tempfile::tempdir().unwrap();
        let mut base = Config::parse(&dir.path().join("llmapi.yaml"), LB_YAML).unwrap();
        base.add_provider(
            "third".into(),
            ProviderConfig::upstream(Protocol::Anthropic, "https://third.test", None),
        )
        .unwrap();
        let members = vec![
            "secondary".to_string(),
            "third".to_string(),
            "primary".to_string(),
        ];
        base.providers
            .insert("pool".into(), ProviderConfig::lb(members.clone()));
        for extension in ["yaml", "yml", "toml", "json"] {
            let path = dir.path().join(format!("llmapi.{extension}"));
            let config = base.clone();
            config.save(&path).unwrap();

            let loaded = Config::load(&path).unwrap();
            assert_eq!(
                loaded.providers["pool"].as_lb().unwrap().members,
                members,
                "{extension}"
            );
            assert_eq!(
                loaded.providers["primary"].as_upstream().unwrap().protocol,
                Protocol::OpenAiChat
            );
            assert_eq!(loaded, config, "{extension}");
        }
    }

    #[test]
    fn lb_serialization_does_not_fake_address_or_key() {
        let config = Config::parse(Path::new("llmapi.yaml"), LB_YAML).unwrap();

        let yaml: serde_yaml::Value =
            serde_yaml::from_str(&serde_yaml::to_string(&config).unwrap()).unwrap();
        let pool = &yaml["providers"]["pool"];
        assert_eq!(pool["type"], "lb");
        assert_eq!(pool["members"].as_sequence().unwrap().len(), 2);
        assert!(pool.get("baseurl").is_none());
        assert!(pool.get("apikey").is_none());

        let toml: toml::Value = toml::from_str(&toml::to_string_pretty(&config).unwrap()).unwrap();
        let pool = &toml["providers"]["pool"];
        assert_eq!(pool["type"].as_str(), Some("lb"));
        assert!(pool.get("baseurl").is_none());
        assert!(pool.get("apikey").is_none());
    }

    #[test]
    fn rejects_invalid_lb_definitions() {
        let cases = [
            ("members: []", ConfigErrorKind::Empty),
            ("members: [primary, primary]", ConfigErrorKind::Duplicate),
            ("members: [missing]", ConfigErrorKind::Unknown),
            ("members: [pool]", ConfigErrorKind::SelfReference),
            ("members: [other]", ConfigErrorKind::Nested),
        ];
        for (members, kind) in cases {
            let mut body = LB_YAML.replace("members: [primary, secondary]", members);
            if kind == ConfigErrorKind::Nested {
                body = format!("{body}  other:\n    type: lb\n    members: [primary]\n");
            }
            let result = Config::parse(Path::new("llmapi.yaml"), &body);
            let error = result.unwrap_err();
            match kind {
                ConfigErrorKind::Empty => {
                    assert!(matches!(error, ConfigError::EmptyLbMembers(_)), "{members}")
                }
                ConfigErrorKind::Duplicate => {
                    assert!(matches!(error, ConfigError::DuplicateLbMember { .. }))
                }
                ConfigErrorKind::Unknown => {
                    assert!(matches!(error, ConfigError::LbMemberNotFound { .. }))
                }
                ConfigErrorKind::SelfReference => {
                    assert!(matches!(error, ConfigError::LbSelfReference(_)))
                }
                ConfigErrorKind::Nested => {
                    assert!(matches!(error, ConfigError::NestedLb { .. }))
                }
            }
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum ConfigErrorKind {
        Empty,
        Duplicate,
        Unknown,
        SelfReference,
        Nested,
    }

    #[test]
    fn rejects_mixed_lb_and_upstream_fields() {
        for body in [
            "default: pool\nproviders:\n  primary:\n    type: chat\n    baseurl: https://a.test\n  pool:\n    type: lb\n    baseurl: https://b.test\n    members: [primary]\n",
            "default: pool\nproviders:\n  primary:\n    type: chat\n    baseurl: https://a.test\n  pool:\n    type: lb\n    apikey: sk-secret\n    members: [primary]\n",
            "default: primary\nproviders:\n  primary:\n    type: chat\n    baseurl: https://a.test\n    members: [other]\n",
        ] {
            let error = Config::parse(Path::new("llmapi.yaml"), body).unwrap_err();
            assert!(matches!(error, ConfigError::Yaml(_)), "{error}");
        }
    }

    #[test]
    fn rejects_forbidden_fields_even_when_explicitly_null() {
        let yaml_lb_baseurl = "default: pool\nproviders:\n  primary:\n    type: chat\n    baseurl: https://a.test\n  pool:\n    type: lb\n    members: [primary]\n    base_url: null\n";
        let yaml_lb_apikey = "default: pool\nproviders:\n  primary:\n    type: chat\n    baseurl: https://a.test\n  pool:\n    type: lb\n    members: [primary]\n    apikey: null\n";
        let json_lb_baseurl = r#"{"default":"pool","providers":{"primary":{"type":"chat","baseurl":"https://a.test"},"pool":{"type":"lb","members":["primary"],"baseurl":null}}}"#;
        let json_lb_apikey = r#"{"default":"pool","providers":{"primary":{"type":"chat","baseurl":"https://a.test"},"pool":{"type":"lb","members":["primary"],"api_key":null}}}"#;
        let yaml_upstream_members = "default: primary\nproviders:\n  primary:\n    type: chat\n    baseurl: https://a.test\n    members: null\n";
        let json_upstream_members = r#"{"default":"primary","providers":{"primary":{"type":"chat","baseurl":"https://a.test","members":null}}}"#;

        for (name, body, forbidden) in [
            ("llmapi.yaml", yaml_lb_baseurl, "baseurl"),
            ("llmapi.yaml", yaml_lb_apikey, "apikey"),
            ("llmapi.json", json_lb_baseurl, "baseurl"),
            ("llmapi.json", json_lb_apikey, "apikey"),
            ("llmapi.yaml", yaml_upstream_members, "members"),
            ("llmapi.json", json_upstream_members, "members"),
        ] {
            let error = Config::parse(Path::new(name), body).unwrap_err();
            assert!(
                error.to_string().contains(forbidden),
                "{name}: {body} => {error}"
            );
        }
    }

    #[test]
    fn explicit_null_upstream_key_is_still_accepted() {
        let body = "default: primary\nproviders:\n  primary:\n    type: chat\n    baseurl: https://a.test\n    apikey: null\n";
        let config = Config::parse(Path::new("llmapi.yaml"), body).unwrap();
        assert_eq!(
            config.providers["primary"].as_upstream().unwrap().api_key,
            None
        );
    }

    #[test]
    fn single_member_lb_and_automatic_codex_member_are_valid() {
        let body = "default: pool\nproviders:\n  primary:\n    type: chat\n    baseurl: https://a.test\n  pool:\n    type: lb\n    members: [primary]\n  solo:\n    type: lb\n    members: [codex]\n";
        let mut config = Config::parse(Path::new("llmapi.yaml"), body).unwrap();
        config.injects.codex = true;
        assert_eq!(
            config.providers["pool"].as_lb().unwrap().members,
            ["primary"]
        );
        assert_eq!(config.providers["solo"].as_lb().unwrap().members, ["codex"]);
        assert!(config.with_codex(true).provider(Some("codex")).is_ok());
    }

    #[test]
    fn configured_codex_provider_takes_priority_over_automatic_one() {
        let body = "default: pool\nproviders:\n  codex:\n    type: chat\n    baseurl: https://codex.test\n  pool:\n    type: lb\n    members: [codex]\n";
        let mut config = Config::parse(Path::new("llmapi.yaml"), body).unwrap();
        config.injects.codex = true;
        let effective = config.with_codex(true);
        assert_eq!(
            effective.providers["codex"].protocol(),
            Some(Protocol::OpenAiChat)
        );
        assert_eq!(effective.providers.len(), 2);
    }

    #[test]
    fn removing_referenced_provider_fails_without_changes() {
        let mut config = Config::parse(Path::new("llmapi.yaml"), LB_YAML).unwrap();
        let before = config.clone();
        let error = config.remove_provider("primary").unwrap_err();
        assert!(matches!(
            &error,
            ConfigError::ProviderInUse { lb, .. } if lb == "pool"
        ));
        assert!(error.to_string().contains("pool"));
        assert_eq!(config, before);

        config.remove_provider("pool").unwrap();
        assert!(config.providers.contains_key("primary"));
        config.remove_provider("primary").unwrap();
        assert!(!config.providers.contains_key("primary"));
    }

    #[test]
    fn default_can_target_lb_and_removal_reselects() {
        let mut config = Config::parse(Path::new("llmapi.yaml"), LB_YAML).unwrap();
        assert_eq!(config.default, "pool");
        config.remove_provider("pool").unwrap();
        assert_eq!(config.default, "primary");
    }

    #[test]
    fn rejects_missing_default_provider() {
        let error = serde_yaml::from_str::<Config>(CONFIG_YAML)
            .map(|mut config| {
                config.default = "missing".into();
                config.validate().unwrap_err()
            })
            .unwrap();
        assert!(matches!(error, ConfigError::DefaultProviderNotFound(_)));
    }

    #[test]
    fn rejects_a_codex_default_when_codex_injection_is_off() {
        let body = serde_yaml::from_str::<Config>(CONFIG_YAML)
            .map(|mut config| {
                config.default = "codex".into();
                config.injects.codex = false;
                config.validate().unwrap_err()
            })
            .unwrap();
        assert!(matches!(body, ConfigError::DefaultProviderNotFound(_)));

        let mut allowed = serde_yaml::from_str::<Config>(CONFIG_YAML).unwrap();
        allowed.default = "codex".into();
        allowed.injects.codex = true;
        allowed.validate().unwrap();
    }

    #[test]
    fn rejects_empty_server_api_key() {
        let body = CONFIG_YAML.replacen("default:", "apikey: ''\ndefault:", 1);
        let error = Config::parse(Path::new("llmapi.yaml"), &body).unwrap_err();
        assert!(matches!(error, ConfigError::EmptyServerApiKey));
    }

    #[test]
    fn removing_last_provider_keeps_config_loadable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("llmapi.yaml");
        let mut config = Config::parse(&path, CONFIG_YAML).unwrap();
        assert!(matches!(
            config.remove_provider("missing"),
            Err(ConfigError::ProviderNotFound(_))
        ));
        config.remove_provider("deepseek").unwrap();
        assert_eq!(config.default, "anthropic");
        config.remove_provider("anthropic").unwrap();
        config.remove_provider("openai").unwrap();
        assert!(config.default.is_empty());
        config.save(&path).unwrap();
        assert_eq!(Config::load(&path).unwrap(), config);
    }

    #[test]
    fn provider_type_accepts_canonical_and_short_names() {
        assert_eq!(Provider::from_str("chat").unwrap(), Provider::OpenAiChat);
        assert_eq!(
            Provider::from_str("openai-responses").unwrap(),
            Provider::OpenAiResponses
        );
        assert_eq!(Provider::from_str("messages").unwrap(), Provider::Anthropic);
        assert_eq!(Provider::from_str("lb").unwrap(), Provider::Lb);
        assert_eq!(Provider::Lb.as_str(), "lb");
        assert_eq!(Provider::Lb.protocol(), None);
    }
}
