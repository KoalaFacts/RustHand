//! The services `login <service>` knows, and the places their addresses leave open.

use regex::Regex;
use rusthand_runtime::pricing::base_model;
use rusthand_runtime::providers::{self, ANTHROPIC, CHAT, RESPONSES};
use serde_json::{Map, Value};
use std::sync::LazyLock;

/// A built-in service preset. Empty text: it has none (its provider's own address and model are used).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Service {
    pub id: &'static str,
    pub label: &'static str,
    pub provider: &'static str,
    /// The variable its key is read from, the one its vendor's own SDK reads. Empty for the services that take the
    /// person's Google Cloud sign-in instead.
    pub api_key_env: &'static str,
    /// May leave places open: `{region}`, `{resource}`, `{project}`.
    pub api_base: &'static str,
    /// Which models an account may call can depend on the account, so this is only a starting point.
    pub model: &'static str,
    /// The service calls a model by the deployment the person made of it (Azure), so its name is asked for.
    pub deployment: bool,
}

impl Service {
    /// Signed with the Google Cloud sign-in rather than a key.
    pub fn google(&self) -> bool {
        self.api_key_env.is_empty()
    }
}

pub const SERVICES: [Service; 22] = [
    Service {
        id: "openai",
        label: "OpenAI",
        provider: RESPONSES,
        api_key_env: "OPENAI_API_KEY",
        api_base: "",
        model: "",
        deployment: false,
    },
    Service {
        id: "anthropic",
        label: "Anthropic",
        provider: ANTHROPIC,
        api_key_env: "ANTHROPIC_API_KEY",
        api_base: "",
        model: "",
        deployment: false,
    },
    Service {
        id: "openrouter",
        label: "OpenRouter",
        provider: CHAT,
        api_key_env: "OPENROUTER_API_KEY",
        api_base: "https://openrouter.ai/api/v1",
        model: "anthropic/claude-opus-5.5",
        deployment: false,
    },
    Service {
        id: "gemini",
        label: "Google Gemini",
        provider: CHAT,
        api_key_env: "GEMINI_API_KEY",
        api_base: "https://generativelanguage.googleapis.com/v1beta/openai",
        model: "gemini-4-neon",
        deployment: false,
    },
    Service {
        id: "deepseek",
        label: "DeepSeek",
        provider: CHAT,
        api_key_env: "DEEPSEEK_API_KEY",
        api_base: "https://api.deepseek.com/v1",
        model: "deepseek-v4-pro",
        deployment: false,
    },
    Service {
        id: "kimi",
        label: "Moonshot Kimi",
        provider: CHAT,
        api_key_env: "MOONSHOT_API_KEY",
        api_base: "https://api.moonshot.ai/v1",
        model: "kimi-k3.1-pro",
        deployment: false,
    },
    Service {
        id: "kimi-cn",
        label: "Moonshot Kimi (CN)",
        provider: CHAT,
        api_key_env: "MOONSHOT_API_KEY",
        api_base: "https://api.moonshot.cn/v1",
        model: "kimi-k3.1-pro",
        deployment: false,
    },
    Service {
        id: "qwen",
        label: "Alibaba Qwen",
        provider: CHAT,
        api_key_env: "DASHSCOPE_API_KEY",
        api_base: "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
        model: "qwen3.8-max",
        deployment: false,
    },
    Service {
        id: "qwen-cn",
        label: "Alibaba Qwen (CN)",
        provider: CHAT,
        api_key_env: "DASHSCOPE_API_KEY",
        api_base: "https://dashscope.aliyuncs.com/compatible-mode/v1",
        model: "qwen3.8-max",
        deployment: false,
    },
    Service {
        id: "zai",
        label: "Z.ai GLM",
        provider: CHAT,
        api_key_env: "ZAI_API_KEY",
        api_base: "https://api.z.ai/api/paas/v4",
        model: "glm-5.3",
        deployment: false,
    },
    Service {
        id: "zhipu",
        label: "Zhipu GLM (CN)",
        provider: CHAT,
        api_key_env: "ZHIPU_API_KEY",
        api_base: "https://open.bigmodel.cn/api/paas/v4",
        model: "glm-5.3",
        deployment: false,
    },
    Service {
        id: "minimax",
        label: "MiniMax",
        provider: CHAT,
        api_key_env: "MINIMAX_API_KEY",
        api_base: "https://api.minimax.io/v1",
        model: "MiniMax-M3",
        deployment: false,
    },
    Service {
        id: "minimax-cn",
        label: "MiniMax (CN)",
        provider: CHAT,
        api_key_env: "MINIMAX_API_KEY",
        api_base: "https://api.minimax.cn/v1",
        model: "MiniMax-M3",
        deployment: false,
    },
    Service {
        id: "xai",
        label: "xAI",
        provider: CHAT,
        api_key_env: "XAI_API_KEY",
        api_base: "https://api.x.ai/v1",
        model: "grok-4.7",
        deployment: false,
    },
    Service {
        id: "groq",
        label: "Groq",
        provider: CHAT,
        api_key_env: "GROQ_API_KEY",
        api_base: "https://api.groq.com/openai/v1",
        model: "openai/gpt-oss-120b",
        deployment: false,
    },
    Service {
        id: "mistral",
        label: "Mistral",
        provider: CHAT,
        api_key_env: "MISTRAL_API_KEY",
        api_base: "https://api.mistral.ai/v1",
        model: "mistral-large-4",
        deployment: false,
    },
    Service {
        id: "bedrock",
        label: "Amazon Bedrock",
        provider: ANTHROPIC,
        api_key_env: "AWS_BEARER_TOKEN_BEDROCK",
        api_base: "https://bedrock-runtime.{region}.amazonaws.com/anthropic",
        model: "global.anthropic.claude-opus-5-5",
        deployment: false,
    },
    Service {
        id: "bedrock-openai",
        label: "Bedrock (OpenAI API)",
        provider: CHAT,
        api_key_env: "AWS_BEARER_TOKEN_BEDROCK",
        api_base: "https://bedrock-runtime.{region}.amazonaws.com/openai/v1",
        model: "openai.gpt-oss-120b-1:0",
        deployment: false,
    },
    Service {
        id: "azure",
        label: "Azure OpenAI",
        provider: RESPONSES,
        api_key_env: "AZURE_OPENAI_API_KEY",
        api_base: "https://{resource}.openai.azure.com/openai/v1",
        model: "gpt-6.1-sol",
        deployment: true,
    },
    Service {
        id: "azure-claude",
        label: "Azure Foundry Claude",
        provider: ANTHROPIC,
        api_key_env: "ANTHROPIC_FOUNDRY_API_KEY",
        api_base: "https://{resource}.services.ai.azure.com/anthropic",
        model: "claude-opus-5-5",
        deployment: true,
    },
    Service {
        id: "vertex",
        label: "Google Vertex AI",
        provider: CHAT,
        api_key_env: "",
        api_base: "https://aiplatform.googleapis.com/v1/projects/{project}/locations/global/endpoints/openapi",
        model: "google/gemini-4-neon",
        deployment: false,
    },
    Service {
        id: "vertex-claude",
        label: "Vertex AI Claude",
        provider: ANTHROPIC,
        api_key_env: "",
        api_base: "https://aiplatform.googleapis.com/v1/projects/{project}/locations/global",
        model: "claude-opus-5-5",
        deployment: false,
    },
];

pub fn service(id: &str) -> Option<&'static Service> {
    SERVICES.iter().find(|s| s.id == id)
}

/// Context windows used when a service's model list gives none: the ChatGPT plan's (2026-10-11), Anthropic's
/// documented ones (2026-11) and those of the main third-party models.
const CONTEXT_WINDOWS: [(&str, i64); 61] = [
    ("gpt-6.2-astra", 1050000),
    ("gpt-6.2-sol", 1050000),
    ("gpt-6.1-terra", 1050000),
    ("gpt-6.1-sol", 500000),
    ("gpt-6-astra", 272000),
    ("gpt-6-sol", 272000),
    ("gpt-6-luna", 272000),
    ("gpt-5.6-sol", 272000),
    ("gpt-5.6-terra", 272000),
    ("gpt-5.6-luna", 272000),
    ("claude-fable-5-2", 1000000),
    ("claude-fable-5-1", 1000000),
    ("claude-fable-5", 1000000),
    ("claude-opus-5-5", 1000000),
    ("claude-opus-5", 1000000),
    ("claude-opus-4-8", 1000000),
    ("claude-opus-4-7", 1000000),
    ("claude-opus-4-6", 1000000),
    ("claude-sonnet-4-6", 1000000),
    ("claude-sonnet-5-5", 1000000),
    ("claude-sonnet-5", 1000000),
    ("claude-haiku-5-5", 1000000),
    ("claude-haiku-4-5", 200000),
    ("claude-sonnet-4-5", 200000),
    ("claude-opus-4-5", 200000),
    ("gemini-4-neon", 1048576),
    ("gemini-4-hydrogen", 1048576),
    ("gemini-4-carbon", 1048576),
    ("gemini-4-argon", 1048576),
    ("gemini-3.8-flash", 1048576),
    ("gemini-3.1-pro-preview", 1048576),
    ("gemini-2.5-pro", 1048576),
    ("gemini-2.5-flash", 1048576),
    ("deepseek-v4-pro", 1048576),
    ("deepseek-v4.1-flash", 1048576),
    ("deepseek-v4-flash", 1048576),
    ("deepseek-chat", 128000),
    ("deepseek-reasoner", 128000),
    ("kimi-k3.1-pro", 1048576),
    ("kimi-k3", 1048576),
    ("kimi-k2.7-code", 262144),
    ("kimi-k2.6", 262144),
    ("qwen4-max", 1000000),
    ("qwen3.8-max", 1000000),
    ("qwen3.8-flash", 1000000),
    ("glm-5.3", 1048576),
    ("glm-5.3-flash", 1048576),
    ("glm-5", 200000),
    ("glm-4.7", 200000),
    ("MiniMax-M3", 1000000),
    ("MiniMax-M3.1-Flash", 1048576),
    ("minimax-m3", 1000000),
    ("minimax-m3.1-flash", 1048576),
    ("mistral-large-4", 1048576),
    ("mistral-large-4-0", 1048576),
    ("devstral-2512", 262144),
    ("gpt-oss-120b", 131072),
    ("grok-4.7", 500000),
    ("grok-4.6", 500000),
    ("grok-4.5", 500000),
    ("grok-4", 256000),
];

pub fn known_window(model: &str) -> Option<i64> {
    let named = |name: &str| CONTEXT_WINDOWS.iter().find(|(m, _)| *m == name).map(|(_, window)| *window);
    let base = base_model(model);
    named(model).or_else(|| named(&base)).or_else(|| named(&base.to_lowercase()))
}

/// What a preset's address leaves open, filled in at sign-in.
#[derive(Debug)]
pub struct Place {
    pub name: &'static str,
    /// What a value must match, so that no value can move the address to another host.
    pub pattern: &'static str,
    pub what: &'static str,
    /// The variables the vendor's own tools read it from.
    variables: &'static [&'static str],
    /// Offered when no variable is set.
    offered: &'static str,
}

pub const PLACES: [Place; 3] = [
    Place {
        name: "region",
        pattern: r"[a-z]{2}(?:-[a-z]+)+-[0-9]{1,2}",
        what: "a region name like us-east-1",
        variables: &["AWS_REGION", "AWS_DEFAULT_REGION"],
        offered: "us-east-1",
    },
    Place {
        name: "resource",
        pattern: r"[a-z0-9](?:[a-z0-9-]{0,62}[a-z0-9])?",
        what: "a resource name like my-resource",
        variables: &[],
        offered: "",
    },
    Place {
        name: "project",
        pattern: r"[a-z][a-z0-9-]{4,28}[a-z0-9]",
        what: "a Google Cloud project ID like my-project",
        variables: &["GOOGLE_CLOUD_PROJECT", "CLOUDSDK_CORE_PROJECT", "GCLOUD_PROJECT"],
        offered: "",
    },
];

/// Whether all of `text` matches `pattern`.
fn full_match(pattern: &str, text: &str) -> bool {
    Regex::new(&format!(r"\A(?:{pattern})\z")).is_ok_and(|re| re.is_match(text))
}

impl Place {
    fn hole(&self) -> String {
        format!("{{{}}}", self.name)
    }

    /// The value offered first: from the vendor's variable, else the preset's; empty when only the person knows it.
    pub fn offered(&self) -> String {
        let set = self.variables.iter().filter_map(|name| std::env::var(name).ok());
        let mut fitting = set.map(|v| v.trim().to_string()).filter(|v| full_match(self.pattern, v));
        fitting.next().unwrap_or_else(|| self.offered.into())
    }

    /// What is wrong with `value`, in words for the person.
    pub fn problem(&self, value: &str) -> Option<String> {
        match value {
            "" => Some(format!("Enter {}.", self.what)),
            v if full_match(self.pattern, v) => None,
            v => Some(format!("'{v}' is not {}.", self.what)),
        }
    }
}

/// The places a service's address leaves open.
pub fn places(service: &Service) -> Vec<&'static Place> {
    PLACES.iter().filter(|p| service.api_base.contains(&p.hole())).collect()
}

/// What a service sets besides its provider: its address (with the values of `given` filled in, by place name), the
/// variable its key is saved under and its model (`model`, an Azure deployment's name, else the preset's). Nothing for
/// the two whose provider is the service. An error when a place is missing or malformed.
pub fn settings(
    service: &Service,
    given: &[(&str, String)],
    model: Option<&str>,
) -> Result<Map<String, Value>, String> {
    let mut out = Map::new();
    if service.api_base.is_empty() {
        return Ok(out);
    }
    let mut base = service.api_base.to_string();
    for place in places(service) {
        let named = given.iter().find(|(name, value)| *name == place.name && !value.is_empty());
        let value = named.map_or_else(|| place.offered(), |(_, value)| value.trim().to_string());
        if let Some(problem) = place.problem(&value) {
            return Err(problem);
        }
        base = base.replace(&place.hole(), &value);
    }
    out.insert("api_base".into(), base.into());
    match service.google() {
        true => out.insert("auth".into(), "google".into()),
        false => out.insert("api_key_env".into(), service.api_key_env.into()),
    };
    out.insert("model".into(), model.filter(|m| !m.is_empty()).unwrap_or(service.model).into());
    Ok(out)
}

/// The preset an address belongs to, in whichever region it names; `None` for an address of the person's own.
pub fn of_address(provider: &str, api_base: &str) -> Option<&'static Service> {
    static ADDRESSES: LazyLock<Vec<(String, &'static Service)>> = LazyLock::new(|| {
        let pattern = |service: &Service| {
            let own = match service.api_base {
                "" => providers::get(Some(service.provider)).map_or("", |p| p.api_base()),
                base => base,
            };
            PLACES.iter().fold(regex::escape(own.trim_end_matches('/')), |text, place| {
                text.replace(&regex::escape(&place.hole()), place.pattern)
            })
        };
        SERVICES.iter().map(|s| (pattern(s), s)).collect()
    });
    let base = api_base.trim_end_matches('/');
    ADDRESSES.iter().find(|(re, s)| s.provider == provider && full_match(re, base)).map(|(_, s)| *s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusthand_runtime::pricing;

    #[test]
    fn an_address_is_filled_in_and_found_again() {
        let azure = service("azure").unwrap();
        assert_eq!(settings(azure, &[], None).unwrap_err(), "Enter a resource name like my-resource.");
        let named = [("resource", "my-res".to_string())];
        let set = settings(azure, &named, Some("mine")).unwrap();
        assert_eq!(set["api_base"], "https://my-res.openai.azure.com/openai/v1");
        assert_eq!((&set["model"], &set["api_key_env"]), (&"mine".into(), &"AZURE_OPENAI_API_KEY".into()));
        assert_eq!(of_address(RESPONSES, set["api_base"].as_str().unwrap()), Some(azure));
        for bad in ["evil.example/", "a b", "UPPER", "x.y"] {
            let why = settings(azure, &[("resource", bad.to_string())], None).unwrap_err();
            assert_eq!(why, format!("'{bad}' is not a resource name like my-resource."));
        }
        let bedrock = service("bedrock").unwrap();
        let set = settings(bedrock, &[("region", "eu-west-1".to_string())], None).unwrap();
        assert_eq!(set["api_base"], "https://bedrock-runtime.eu-west-1.amazonaws.com/anthropic");
        assert_eq!(of_address(ANTHROPIC, set["api_base"].as_str().unwrap()), Some(bedrock));
    }

    #[test]
    fn plain_services_are_found_by_their_address() {
        for s in SERVICES.iter().filter(|s| !s.api_base.is_empty() && places(s).is_empty()) {
            assert_eq!(of_address(s.provider, &format!("{}/", s.api_base)), Some(s));
        }
        assert_eq!(of_address(RESPONSES, "https://api.openai.com/v1").unwrap().id, "openai");
        assert_eq!(of_address(ANTHROPIC, "https://api.anthropic.com").unwrap().id, "anthropic");
        assert_eq!(of_address(CHAT, "http://127.0.0.1:4000/v1"), None);
        assert!(settings(service("openai").unwrap(), &[], None).unwrap().is_empty());
        let vertex = settings(service("vertex").unwrap(), &[("project", "my-project".into())], None).unwrap();
        assert_eq!((&vertex["auth"], vertex.get("api_key_env")), (&"google".into(), None));
    }

    #[test]
    fn windows_are_found_through_a_gateways_name_and_have_prices() {
        for name in ["claude-sonnet-4-6", "claude-opus-4-7", "claude-opus-4-6", "claude-opus-4-8", "claude-haiku-5-5"] {
            assert_eq!(known_window(&format!("gw-anthropic-{name}")), Some(1_000_000), "{name}");
        }
        assert_eq!(known_window("gw-anthropic-claude-haiku-4-5"), Some(200_000));
        assert_eq!(known_window("unknown-model"), None);
        let ours =
            CONTEXT_WINDOWS.iter().map(|(m, _)| *m).filter(|m| m.starts_with("claude-") || m.starts_with("gpt-"));
        let unpriced: Vec<&str> = ours.filter(|m| pricing::built_in(m).is_none()).collect();
        assert!(unpriced.is_empty(), "{unpriced:?}");
    }
}
