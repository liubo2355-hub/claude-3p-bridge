use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::process::Command;

pub const PROFILE_UUID: &str = "00000000-0000-4000-8000-000000003201";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiProvider {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub api_key: String,
    #[serde(default = "default_bearer")]
    pub auth_scheme: String, // "bearer" | "x-api-key"
    #[serde(default = "default_anthropic")]
    pub api_format: String, // "anthropic" | "openai"
}

fn default_bearer() -> String {
    "bearer".to_string()
}

fn default_anthropic() -> String {
    "anthropic".to_string()
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelRoute {
    pub claude_route: String,
    pub target_model: String,
    pub label: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// References `ApiProvider.id` (empty = first provider)
    #[serde(default)]
    pub provider_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BridgeConfig {
    #[serde(default)]
    pub provider_name: String,
    #[serde(default)]
    pub upstream_base_url: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default = "default_bearer")]
    pub auth_scheme: String,
    #[serde(default = "default_port")]
    pub listen_port: u16,
    #[serde(default = "default_pdf_mode")]
    pub pdf_mode: String,
    #[serde(default = "default_pdf_pages")]
    pub pdf_max_image_pages: usize,
    #[serde(default)]
    pub providers: Vec<ApiProvider>,
    #[serde(default)]
    pub routes: Vec<ModelRoute>,
}

fn default_port() -> u16 {
    18789
}

fn default_pdf_mode() -> String {
    "text_and_images".to_string()
}

fn default_pdf_pages() -> usize {
    12
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            provider_name: "Moonshot Kimi (国内站)".to_string(),
            upstream_base_url: "https://api.moonshot.cn/anthropic".to_string(),
            api_key: String::new(),
            auth_scheme: "bearer".to_string(),
            listen_port: 18789,
            pdf_mode: "text_and_images".to_string(),
            pdf_max_image_pages: 12,
            providers: vec![
                ApiProvider {
                    id: "moonshot_cn".to_string(),
                    name: "Moonshot Kimi (国内站)".to_string(),
                    base_url: "https://api.moonshot.cn/anthropic".to_string(),
                    api_key: String::new(),
                    auth_scheme: "bearer".to_string(),
                    api_format: "anthropic".to_string(),
                },
                ApiProvider {
                    id: "deepseek".to_string(),
                    name: "DeepSeek".to_string(),
                    base_url: "https://api.deepseek.com/anthropic".to_string(),
                    api_key: String::new(),
                    auth_scheme: "bearer".to_string(),
                    api_format: "anthropic".to_string(),
                },
            ],
            routes: vec![
                ModelRoute {
                    claude_route: "claude-sonnet-5-6".to_string(),
                    target_model: "kimi-k3.2-flash".to_string(),
                    label: "Kimi 3.2 Flash".to_string(),
                    enabled: true,
                    provider_id: "moonshot_cn".to_string(),
                },
                ModelRoute {
                    claude_route: "claude-opus-5-6".to_string(),
                    target_model: "kimi-k3.1-pro".to_string(),
                    label: "Kimi 3.1 Pro".to_string(),
                    enabled: false,
                    provider_id: "moonshot_cn".to_string(),
                },
                ModelRoute {
                    claude_route: "claude-haiku-5-5".to_string(),
                    target_model: "kimi-k2.7-code".to_string(),
                    label: "Kimi K2.7 Code".to_string(),
                    enabled: false,
                    provider_id: "moonshot_cn".to_string(),
                },
            ],
        }
    }
}

impl BridgeConfig {
    pub fn normalize(&mut self) {
        if self.providers.is_empty() {
            let primary_url = if self.upstream_base_url.trim().is_empty() {
                "https://api.moonshot.cn/anthropic".to_string()
            } else {
                self.upstream_base_url.trim().to_string()
            };
            let primary_name = if self.provider_name.trim().is_empty() {
                "Moonshot Kimi (国内站)".to_string()
            } else {
                self.provider_name.trim().to_string()
            };
            self.providers.push(ApiProvider {
                id: "moonshot_cn".to_string(),
                name: primary_name,
                base_url: primary_url,
                api_key: self.api_key.trim().to_string(),
                auth_scheme: if self.auth_scheme.trim().is_empty() {
                    "bearer".to_string()
                } else {
                    self.auth_scheme.trim().to_string()
                },
                api_format: "anthropic".to_string(),
            });
            self.providers.push(ApiProvider {
                id: "deepseek".to_string(),
                name: "DeepSeek".to_string(),
                base_url: "https://api.deepseek.com/anthropic".to_string(),
                api_key: String::new(),
                auth_scheme: "bearer".to_string(),
                api_format: "anthropic".to_string(),
            });
        }
        let default_pid = self.providers[0].id.clone();
        for r in &mut self.routes {
            if r.provider_id.trim().is_empty()
                || !self.providers.iter().any(|p| p.id == r.provider_id)
            {
                r.provider_id = default_pid.clone();
            }
        }
        // Keep legacy top-level fields synced with first provider
        self.provider_name = self.providers[0].name.clone();
        self.upstream_base_url = self.providers[0].base_url.clone();
        self.api_key = self.providers[0].api_key.clone();
        self.auth_scheme = self.providers[0].auth_scheme.clone();
    }

    pub fn find_provider(&self, id: &str) -> Option<&ApiProvider> {
        self.providers
            .iter()
            .find(|p| p.id == id)
            .or_else(|| self.providers.first())
    }
}

pub fn claude_3p_dir() -> PathBuf {
    let base = dirs::data_local_dir().unwrap_or_else(|| PathBuf::from("."));
    base.join("Claude-3p")
}

pub fn bridge_config_path() -> PathBuf {
    claude_3p_dir().join("bridge_app_config.json")
}

pub fn load_config() -> BridgeConfig {
    let path = bridge_config_path();
    if let Ok(raw) = fs::read_to_string(&path) {
        if let Ok(mut cfg) = serde_json::from_str::<BridgeConfig>(&raw) {
            cfg.normalize();
            return cfg;
        }
    }

    let mut cfg = BridgeConfig::default();
    let legacy_profile = claude_3p_dir()
        .join("configLibrary")
        .join(format!("{PROFILE_UUID}.json"));
    if let Ok(raw) = fs::read_to_string(legacy_profile) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let Some(k) = v.get("inferenceGatewayApiKey").and_then(|x| x.as_str()) {
                if !k.is_empty() && !k.starts_with("__sealed__") {
                    cfg.providers[0].api_key = k.to_string();
                }
            }
        }
    }
    cfg.normalize();
    let _ = save_config(&cfg);
    cfg
}

pub fn save_config(cfg: &BridgeConfig) -> Result<(), String> {
    let mut normalized = cfg.clone();
    normalized.normalize();
    let path = bridge_config_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建目录失败: {e}"))?;
    }
    let json =
        serde_json::to_string_pretty(&normalized).map_err(|e| format!("序列化失败: {e}"))?;
    fs::write(&path, json).map_err(|e| format!("写入配置失败: {e}"))
}

pub fn apply_to_claude_desktop(cfg: &BridgeConfig) -> Result<String, String> {
    let root = claude_3p_dir();
    let lib_dir = root.join("configLibrary");
    fs::create_dir_all(&lib_dir).map_err(|e| format!("创建 Claude-3p 目录失败: {e}"))?;

    let deploy_cfg = serde_json::json!({ "deploymentMode": "3p" });
    fs::write(
        root.join("claude_desktop_config.json"),
        serde_json::to_string_pretty(&deploy_cfg).unwrap(),
    )
    .map_err(|e| format!("写入 claude_desktop_config.json 失败: {e}"))?;

    let meta = serde_json::json!({
        "appliedId": PROFILE_UUID,
        "entries": [
            {
                "id": PROFILE_UUID,
                "name": "Claude 3P Bridge"
            }
        ]
    });
    fs::write(
        lib_dir.join("_meta.json"),
        serde_json::to_string_pretty(&meta).unwrap(),
    )
    .map_err(|e| format!("写入 _meta.json 失败: {e}"))?;

    let mut models: Vec<serde_json::Value> = cfg
        .routes
        .iter()
        .filter(|r| r.enabled && !r.claude_route.trim().is_empty())
        .map(|r| {
            serde_json::json!({
                "name": r.claude_route.trim(),
                "labelOverride": if r.label.trim().is_empty() { r.target_model.trim() } else { r.label.trim() }
            })
        })
        .collect();

    if models.is_empty() {
        models.push(serde_json::json!({
            "name": "claude-sonnet-5-6",
            "labelOverride": "Kimi 3.2 Flash"
        }));
    }

    let first_key = cfg
        .providers
        .first()
        .map(|p| p.api_key.as_str())
        .filter(|k| !k.trim().is_empty())
        .unwrap_or("bridge-local-key");

    let profile = serde_json::json!({
        "inferenceProvider": "gateway",
        "inferenceCredentialKind": "static",
        "inferenceGatewayBaseUrl": format!("http://127.0.0.1:{}", cfg.listen_port),
        "inferenceGatewayApiKey": first_key,
        "inferenceGatewayAuthScheme": "bearer",
        "inferenceModels": models,
        "allowedEgressHosts": ["*"]
    });

    fs::write(
        lib_dir.join(format!("{PROFILE_UUID}.json")),
        serde_json::to_string_pretty(&profile).unwrap(),
    )
    .map_err(|e| format!("写入 3P Profile 失败: {e}"))?;

    Ok(format!(
        "已写入 Claude Desktop 3P 配置（{} 个模型路由）",
        models.len()
    ))
}

pub fn is_claude_desktop_running() -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        if let Ok(out) = Command::new("tasklist")
            .args(["/FI", "IMAGENAME eq Claude.exe", "/NH"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        {
            let s = String::from_utf8_lossy(&out.stdout).to_lowercase();
            return s.contains("claude.exe");
        }
    }
    false
}

pub fn restart_claude_desktop() -> Result<String, String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;

        let _ = Command::new("taskkill")
            .args(["/F", "/IM", "Claude.exe"])
            .creation_flags(CREATE_NO_WINDOW)
            .output();

        std::thread::sleep(std::time::Duration::from_millis(1200));

        Command::new("explorer.exe")
            .arg("shell:AppsFolder\\Claude_pzs8sxrjxfjjc!Claude")
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("启动 Claude Desktop 失败: {e}"))?;

        return Ok("已重启 Claude Desktop".to_string());
    }
    #[cfg(not(windows))]
    {
        Err("仅支持 Windows 自动重启".to_string())
    }
}

pub fn is_autostart_enabled() -> bool {
    #[cfg(windows)]
    {
        use winreg::enums::HKEY_CURRENT_USER;
        use winreg::RegKey;
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        if let Ok(run) = hkcu.open_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Run") {
            let val: Result<String, _> = run.get_value("Claude3PBridge");
            return val.is_ok();
        }
    }
    false
}

pub fn set_autostart(enabled: bool) -> Result<bool, String> {
    #[cfg(windows)]
    {
        use winreg::enums::{HKEY_CURRENT_USER, KEY_WRITE};
        use winreg::RegKey;
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let run = hkcu
            .open_subkey_with_flags("Software\\Microsoft\\Windows\\CurrentVersion\\Run", KEY_WRITE)
            .map_err(|e| format!("打开注册表失败: {e}"))?;
        if enabled {
            let exe = std::env::current_exe().map_err(|e| format!("获取程序路径失败: {e}"))?;
            let cmd = format!("\"{}\" --minimized", exe.display());
            run.set_value("Claude3PBridge", &cmd)
                .map_err(|e| format!("写入开机自启失败: {e}"))?;
            Ok(true)
        } else {
            let _ = run.delete_value("Claude3PBridge");
            Ok(false)
        }
    }
    #[cfg(not(windows))]
    {
        let _ = enabled;
        Ok(false)
    }
}
