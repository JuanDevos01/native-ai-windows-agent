//! `Metis onboard` — initialize configuration and workspace.
//!
//! Replaces nanobot's `onboard` command:
//! - Creates `~/.metis/config.json` with defaults
//! - Creates workspace directory with template files
//! - Optionally walks through LLM provider + default model and chat channels (TTY only)

use std::io::{self, IsTerminal, Write};

use anyhow::Result;
use colored::Colorize;

use metis_core::config::{load_config, save_config, Config};
use metis_core::utils::{get_data_path, get_default_workspace_path};

/// Run the onboard command.
pub fn run(non_interactive: bool, profile_only: bool) -> Result<()> {
    println!();
    println!("{}", "🦀 Metis — Setup".cyan().bold());
    println!();

    let data_dir = get_data_path();
    let config_path = data_dir.join("config.json");

    // 1. Create config if it doesn't exist
    if config_path.exists() {
        println!(
            "  {} config already exists at {}",
            "✓".green(),
            config_path.display()
        );
    } else {
        let config = load_config(None); // defaults
        save_config(&config, Some(&config_path))?;
        println!(
            "  {} created config at {}",
            "✓".green(),
            config_path.display()
        );
    }

    // 2. Ensure workspace directory
    let workspace = get_default_workspace_path();
    std::fs::create_dir_all(&workspace)?;
    println!(
        "  {} workspace at {}",
        "✓".green(),
        workspace.display()
    );

    // 3. Create memory directory
    let memory_dir = workspace.join("memory");
    std::fs::create_dir_all(&memory_dir)?;
    println!("  {} memory dir at {}", "✓".green(), memory_dir.display());

    // 4. Create template files if they don't exist
    create_template(&workspace.join("AGENTS.md"), AGENTS_TEMPLATE)?;
    create_template(&workspace.join("SOUL.md"), SOUL_TEMPLATE)?;
    create_template(&workspace.join("USER.md"), USER_TEMPLATE)?;
    create_template(&workspace.join("HEARTBEAT.md"), HEARTBEAT_TEMPLATE)?;
    create_template(&memory_dir.join("MEMORY.md"), MEMORY_TEMPLATE)?;

    // 5. Create skills directory with skill-creator
    let skills_dir = workspace.join("skills");
    std::fs::create_dir_all(&skills_dir)?;
    let sc_dir = skills_dir.join("skill-creator");
    if !sc_dir.exists() {
        std::fs::create_dir_all(&sc_dir)?;
        std::fs::write(sc_dir.join("SKILL.md"), SKILL_CREATOR_TEMPLATE)?;
        println!("  {} created skill: skill-creator", "✓".green());
    } else {
        println!("  {} skill-creator already exists", "✓".green());
    }

    // 6. Create sessions + history directories
    let sessions_dir = data_dir.join("sessions");
    std::fs::create_dir_all(&sessions_dir)?;
    let history_dir = data_dir.join("history");
    std::fs::create_dir_all(&history_dir)?;

    let interactive = !non_interactive && io::stdin().is_terminal();
    if interactive {
        println!();
        if profile_only {
            println!("{}", "  Re-onboard profile".cyan().bold());
        } else {
            println!("{}", "  Guided setup (optional)".cyan().bold());
        }
        println!();
        let mut config = load_config(Some(&config_path));
        let mut changed = false;
        let user_profile_path = workspace.join("USER.md");
        let agent_profile_path = workspace.join("AGENTS.md");
        let mut profile_changed = false;
        if prompt_yn(
            "  Set assistant name (what should the agent call itself)?",
            true,
        )? {
            profile_changed |= configure_agent_profile(&agent_profile_path)?;
        }
        if prompt_yn(
            "  Tell Metis about you (name, role, communication style)?",
            true,
        )? {
            profile_changed = configure_user_profile(&user_profile_path)?;
        }
        if !profile_only {
            if prompt_yn(
                "  Configure LLM provider and default model?",
                true,
            )? {
                changed |= configure_provider_and_model(&mut config)?;
            }
            if prompt_yn(
                "  Configure chat channels (Telegram, Discord, WhatsApp, Slack, Email)?",
                false,
            )? {
                changed |= configure_channels(&mut config)?;
            }
        }
        if changed {
            save_config(&config, Some(&config_path))?;
            println!();
            println!("  {} saved {}", "✓".green(), config_path.display());
        }
        if !changed && !profile_changed {
            println!();
            println!(
                "  {}",
                "No config changes (edit ~/.metis/config.json anytime).".dimmed()
            );
        }
    } else if !non_interactive {
        println!();
        if profile_only {
            println!(
                "  {}",
                "Tip: run `Metis onboard --profile-only` in a real terminal (not piped) for profile prompts."
                    .dimmed()
            );
        } else {
            println!(
                "  {}",
                "Tip: run `Metis onboard` in a real terminal (not piped) for guided provider, model, and channel setup."
                    .dimmed()
            );
        }
    }

    println!();
    println!(
        "{}",
        "  Setup complete! Try `Metis status`, then `Metis agent` or `Metis gateway`."
            .green()
    );
    println!();

    Ok(())
}

fn read_line(prompt: &str) -> Result<String> {
    print!("{}", prompt);
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(line.trim().to_string())
}

fn prompt_yn(prompt: &str, default_yes: bool) -> Result<bool> {
    let hint = if default_yes { "Y/n" } else { "y/N" };
    loop {
        let line = read_line(&format!("{prompt} [{hint}]: "))?;
        if line.is_empty() {
            return Ok(default_yes);
        }
        match line.to_lowercase().as_str() {
            "y" | "yes" | "1" | "true" => return Ok(true),
            "n" | "no" | "0" | "false" => return Ok(false),
            _ => println!("  Please enter y or n (or press Enter for default)."),
        }
    }
}

fn prompt_nonempty(prompt: &str) -> Result<String> {
    loop {
        let line = read_line(prompt)?;
        if !line.trim().is_empty() {
            return Ok(line.trim().to_string());
        }
        println!("  This cannot be empty.");
    }
}

fn prompt_choice(prompt: &str, options: &[&str], default: usize) -> Result<usize> {
    println!("{prompt}");
    for (i, option) in options.iter().enumerate() {
        println!("    {}) {}", i + 1, option);
    }

    loop {
        let line = read_line(&format!(
            "  Enter choice [1-{}, default {}]: ",
            options.len(),
            default + 1
        ))?;
        if line.trim().is_empty() {
            return Ok(default);
        }
        if let Ok(n) = line.trim().parse::<usize>() {
            if (1..=options.len()).contains(&n) {
                return Ok(n - 1);
            }
        }
        println!("  Please enter a valid number.");
    }
}

/// Ask user identity + style questions and write USER.md.
///
/// Returns `true` if file content changed.
fn configure_user_profile(path: &std::path::Path) -> Result<bool> {
    let current = std::fs::read_to_string(path).unwrap_or_default();

    let name = prompt_nonempty("  What should I call you? ")?;

    let role_options = [
        "Founder / Product Builder",
        "Software Engineer",
        "Student / Learner",
        "Other (type your own)",
    ];
    let role_choice = prompt_choice("  What best describes your role?", &role_options, 1)?;
    let role = if role_choice == 3 {
        prompt_nonempty("  Enter your role: ")?
    } else {
        role_options[role_choice].to_string()
    };

    let style_options = [
        "Concise - short, direct answers",
        "Balanced - practical detail with examples",
        "Detailed - thorough step-by-step explanations",
        "Other (type your own)",
    ];
    let style_choice = prompt_choice(
        "  How should I communicate with you?",
        &style_options,
        1,
    )?;
    let preferences = if style_choice == 3 {
        prompt_nonempty("  Enter your communication style: ")?
    } else {
        style_options[style_choice].to_string()
    };

    println!();
    println!("  Profile summary:");
    println!("    Name: {}", name);
    println!("    Role: {}", role);
    println!("    Communication Style: {}", preferences);

    if !prompt_yn("  Save this profile?", true)? {
        println!("  {}", "Skipped profile save — keeping current USER.md.".dimmed());
        return Ok(false);
    }

    let new_content = user_profile_template(&name, &role, &preferences);
    if current == new_content {
        println!("  {}", "USER.md already matches your answers.".dimmed());
        return Ok(false);
    }

    std::fs::write(path, new_content)?;
    println!("  {} updated {}", "✓".green(), path.display());
    Ok(true)
}

/// Ask assistant identity and write AGENTS.md.
///
/// Returns `true` if file content changed.
fn configure_agent_profile(path: &std::path::Path) -> Result<bool> {
    let current = std::fs::read_to_string(path).unwrap_or_default();
    let name = read_line("  Assistant name (Enter = Metis): ")?;
    let name = if name.trim().is_empty() {
        "Metis".to_string()
    } else {
        name.trim().to_string()
    };

    let new_content = agent_profile_template(&name);
    if current == new_content {
        println!("  {}", "AGENTS.md already matches your answers.".dimmed());
        return Ok(false);
    }

    std::fs::write(path, new_content)?;
    println!("  {} updated {}", "✓".green(), path.display());
    Ok(true)
}

fn agent_profile_template(name: &str) -> String {
    let name = if name.trim().is_empty() {
        "Metis"
    } else {
        name.trim()
    };

    format!(
        "# Agents\n\n\
Configuration and personality for your AI agents.\n\n\
## Default Agent\n\n\
- **Name**: {name}\n\
- **Role**: Personal AI assistant\n\
- **Style**: Concise, helpful, technical when needed\n"
    )
}

fn user_profile_template(name: &str, role: &str, preferences: &str) -> String {
    let name = if name.trim().is_empty() {
        "(your name)"
    } else {
        name.trim()
    };
    let role = if role.trim().is_empty() {
        "(your role/profession)"
    } else {
        role.trim()
    };
    let preferences = if preferences.trim().is_empty() {
        "(communication preferences)"
    } else {
        preferences.trim()
    };

    format!(
        "# User Profile\n\n\
Tell Metis about yourself so it can personalize its responses.\n\n\
## About Me\n\n\
- **Name**: {name}\n\
- **Role**: {role}\n\
- **Communication Style**: {preferences}\n"
    )
}

/// One choice in the onboarding provider menu.
struct ProviderChoice {
    /// Registry / config name (`anthropic`, `ollama`, ...).
    name: &'static str,
    label: &'static str,
    /// Pre-selected when the live model list contains it; offered as the
    /// default to type when the list can't be fetched. Model names change
    /// often, so the live list is what counts.
    suggested: &'static str,
    /// Where to get a key (cloud) or how to start the server (local).
    hint: &'static str,
}

const PROVIDER_CHOICES: &[ProviderChoice] = &[
    ProviderChoice { name: "anthropic", label: "Anthropic - Claude", suggested: "claude-sonnet-5-5", hint: "key: console.anthropic.com" },
    ProviderChoice { name: "openai", label: "OpenAI - ChatGPT / GPT models", suggested: "gpt-6.3-astra", hint: "key: platform.openai.com" },
    ProviderChoice { name: "gemini", label: "Google - Gemini", suggested: "gemini-3-pro-preview", hint: "key: aistudio.google.com" },
    ProviderChoice { name: "deepseek", label: "DeepSeek", suggested: "deepseek-v4-flash", hint: "key: platform.deepseek.com" },
    ProviderChoice { name: "moonshot", label: "Moonshot - Kimi", suggested: "kimi-k3.1-pro", hint: "key: platform.moonshot.ai (China: base https://api.moonshot.cn/v1)" },
    ProviderChoice { name: "minimax", label: "MiniMax", suggested: "MiniMax-M3", hint: "key: platform.minimax.io (China: base https://api.minimaxi.com/v1)" },
    ProviderChoice { name: "zhipu", label: "Z.ai - GLM", suggested: "glm-5", hint: "key: z.ai (Coding Plan: base https://api.z.ai/api/coding/paas/v4)" },
    ProviderChoice { name: "dashscope", label: "Alibaba - Qwen (DashScope)", suggested: "qwen-plus", hint: "key: Alibaba Cloud Model Studio (China: base https://dashscope.aliyuncs.com/compatible-mode/v1)" },
    ProviderChoice { name: "groq", label: "Groq (fast open models)", suggested: "llama-3.3-70b-versatile", hint: "key: console.groq.com" },
    ProviderChoice { name: "openrouter", label: "OpenRouter (one key, many vendors)", suggested: "anthropic/claude-sonnet-5-5", hint: "key: openrouter.ai/keys" },
    ProviderChoice { name: "ollama", label: "Ollama (local, no key)", suggested: "", hint: "start the Ollama app, or run `ollama serve`" },
    ProviderChoice { name: "lmstudio", label: "LM Studio (local, no key)", suggested: "", hint: "LM Studio > Developer > Start Server" },
    ProviderChoice { name: "llamacpp", label: "llama.cpp llama-server (local, no key)", suggested: "", hint: "run `llama-server -m <model.gguf> --jinja` (--jinja enables tool calls)" },
    ProviderChoice { name: "jan", label: "Jan (local, no key)", suggested: "", hint: "Jan > Settings > Local API Server > Start" },
    ProviderChoice { name: "vllm", label: "vLLM / other OpenAI-compatible server", suggested: "", hint: "any server with /v1/chat/completions (LocalAI, KoboldCpp, text-generation-webui, ...)" },
];

fn provider_slot<'a>(config: &'a mut Config, name: &str) -> Option<&'a mut metis_core::config::schema::ProviderConfig> {
    let p = &mut config.providers;
    Some(match name {
        "anthropic" => &mut p.anthropic,
        "openai" => &mut p.openai,
        "openrouter" => &mut p.openrouter,
        "deepseek" => &mut p.deepseek,
        "groq" => &mut p.groq,
        "zhipu" => &mut p.zhipu,
        "dashscope" => &mut p.dashscope,
        "vllm" => &mut p.vllm,
        "gemini" => &mut p.gemini,
        "moonshot" => &mut p.moonshot,
        "minimax" => &mut p.minimax,
        "aihubmix" => &mut p.aihubmix,
        "ollama" => &mut p.ollama,
        "lmstudio" => &mut p.lmstudio,
        "llamacpp" => &mut p.llamacpp,
        "jan" => &mut p.jan,
        _ => return None,
    })
}

/// Ask the provider which models this key (or local server) can use.
///
/// Onboarding is synchronous and may already be inside a Tokio runtime, so
/// the lookup runs on its own thread with its own small runtime.
fn fetch_models(
    name: &'static str,
    provider: metis_core::config::schema::ProviderConfig,
) -> std::result::Result<Vec<metis_providers::DiscoveredModel>, String> {
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        let mut map = std::collections::HashMap::new();
        map.insert(name.to_string(), provider);
        let (models, errors) = rt.block_on(metis_providers::discover_models(&map));
        if models.is_empty() {
            Err(errors.join("; "))
        } else {
            Ok(models)
        }
    })
    .join()
    .unwrap_or_else(|_| Err("model lookup crashed".into()))
}

/// Let the user pick one of `models`; returns the config-file model id.
fn pick_model(models: &[metis_providers::DiscoveredModel], suggested: &str) -> Result<String> {
    const PAGE: usize = 30;
    let default = models
        .iter()
        .position(|m| m.raw_id.eq_ignore_ascii_case(suggested) || m.id.eq_ignore_ascii_case(suggested))
        .unwrap_or(0);
    let mut filter = String::new();
    loop {
        let shown: Vec<(usize, &metis_providers::DiscoveredModel)> = models
            .iter()
            .enumerate()
            .filter(|(_, m)| filter.is_empty() || m.raw_id.to_lowercase().contains(&filter))
            .collect();
        if shown.is_empty() {
            println!("  No model matches '{filter}'.");
            if prompt_yn(&format!("  Use '{filter}' as the model id anyway?"), false)? {
                return Ok(filter);
            }
            filter.clear();
            continue;
        }
        println!("  Available models ({}):", shown.len());
        for (i, m) in shown.iter().take(PAGE) {
            let mark = if *i == default { "  <- suggested" } else { "" };
            let chat_only = if m.is_chat_only() { "  (no tool calling)" } else { "" };
            println!("    {:>3}) {}{}{}", i + 1, m.raw_id, chat_only.yellow(), mark.green());
        }
        if shown.len() > PAGE {
            println!("    ... {} more - type part of a name to narrow the list", shown.len() - PAGE);
        }
        let line = read_line(&format!(
            "  Number, text to filter, or Enter for {}: ",
            models[default].raw_id
        ))?;
        let line = line.trim();
        if line.is_empty() {
            return Ok(models[default].id.clone());
        }
        if let Ok(n) = line.parse::<usize>() {
            if (1..=models.len()).contains(&n) {
                return Ok(models[n - 1].id.clone());
            }
            println!("  Please enter a number from the list.");
            continue;
        }
        if let Some(m) = models.iter().find(|m| m.raw_id.eq_ignore_ascii_case(line)) {
            return Ok(m.id.clone());
        }
        filter = line.to_lowercase();
    }
}

/// Returns `true` if config was modified.
fn configure_provider_and_model(config: &mut Config) -> Result<bool> {
    let mut labels: Vec<&str> = PROVIDER_CHOICES.iter().map(|c| c.label).collect();
    labels.push("Skip");
    let skip = labels.len() - 1;
    let idx = prompt_choice(
        "  LLM provider (API key input is echoed in this terminal):",
        &labels,
        skip,
    )?;
    if idx == skip {
        return Ok(false);
    }
    let choice = &PROVIDER_CHOICES[idx];
    let Some(spec) = metis_providers::registry::find_by_name(choice.name) else {
        return Ok(false);
    };
    let default_base = spec.default_api_base.unwrap_or("");
    println!("  {}", choice.hint.dimmed());

    let mut provider = provider_slot(config, choice.name)
        .map(|p| p.clone())
        .unwrap_or_default();

    if !spec.is_local {
        let have = !provider.api_key.is_empty();
        let prompt = if have {
            "  Paste API key (Enter = keep the saved key): "
        } else {
            "  Paste API key (Enter to skip): "
        };
        let key = read_line(prompt)?;
        if !key.is_empty() {
            provider.api_key = key;
        } else if !have {
            println!("  {}", "Skipped - no API key stored.".dimmed());
            return Ok(false);
        }
    }

    let current_base = provider.api_base.clone().unwrap_or_else(|| default_base.to_string());
    let base = read_line(&format!(
        "  {} URL (Enter = {}): ",
        if spec.is_local { "Server" } else { "API base" },
        if current_base.is_empty() { "none" } else { &current_base }
    ))?;
    let base = if base.is_empty() { current_base } else { base.trim_end_matches('/').to_string() };
    provider.api_base = (!base.is_empty() && base != default_base).then_some(base.clone());

    println!("  {}", "Looking up the models you can use...".dimmed());
    let model_id = match fetch_models(choice.name, provider.clone()) {
        Ok(models) => pick_model(&models, choice.suggested)?,
        Err(e) => {
            if spec.is_local {
                println!(
                    "  {} Could not reach {} at {} ({e}).",
                    "!".yellow(),
                    spec.display_name,
                    if base.is_empty() { "?" } else { &base }
                );
                println!("    {}", choice.hint.dimmed());
            } else {
                println!("  {} Could not list models ({e}). Check the key, or type a model id.", "!".yellow());
            }
            let typed = if choice.suggested.is_empty() {
                prompt_nonempty("  Model id: ")?
            } else {
                let t = read_line(&format!("  Model id (Enter = {}): ", choice.suggested))?;
                if t.is_empty() { choice.suggested.to_string() } else { t }
            };
            metis_providers::registry::qualified_model_id(&typed, spec)
        }
    };

    if let Some(slot) = provider_slot(config, choice.name) {
        *slot = provider;
    }
    config.agents.defaults.model = model_id;
    println!(
        "  {} model set to {}",
        "✓".green(),
        config.agents.defaults.model
    );
    Ok(true)
}

/// Returns `true` if config was modified.
fn configure_channels(config: &mut Config) -> Result<bool> {
    let mut changed = false;

    let tg = read_line("  Telegram bot token (Enter to skip): ")?;
    if !tg.is_empty() {
        config.channels.telegram.token = tg;
        changed = true;
        println!("  {} Telegram token saved", "✓".green());
    }

    let dc = read_line("  Discord bot token (Enter to skip): ")?;
    if !dc.is_empty() {
        config.channels.discord.token = dc;
        changed = true;
        println!("  {} Discord token saved", "✓".green());
    }

    println!(
        "  {}",
        "WhatsApp uses a small Node.js bridge (in the Metis repo under `bridge/`). After onboarding,"
            .dimmed()
    );
    println!(
        "  {}",
        "run `metis channels login` to scan the QR code. The URL below is where Metis connects to that bridge."
            .dimmed()
    );
    let wa = read_line(
        "  Enable WhatsApp? Type 'default' for ws://localhost:3001, a custom URL, or Enter to skip: ",
    )?;
    if wa.eq_ignore_ascii_case("default") || wa.eq_ignore_ascii_case("d") {
        config.channels.whatsapp.bridge_url = "ws://localhost:3001".to_string();
        changed = true;
        println!("  {} WhatsApp bridge URL set to ws://localhost:3001", "✓".green());
    } else if !wa.is_empty() {
        config.channels.whatsapp.bridge_url = wa;
        changed = true;
        println!("  {} WhatsApp bridge URL saved", "✓".green());
    }

    let slack_b = read_line("  Slack bot token xoxb-... (Enter to skip): ")?;
    if !slack_b.is_empty() {
        config.channels.slack.bot_token = slack_b;
        let slack_a = read_line("  Slack app token xapp-... (required for Socket Mode): ")?;
        if slack_a.is_empty() {
            println!(
                "  {}",
                "Slack app token missing — bot token not saved.".yellow()
            );
            config.channels.slack.bot_token.clear();
        } else {
            config.channels.slack.app_token = slack_a;
            changed = true;
            println!("  {} Slack tokens saved", "✓".green());
        }
    }

    if prompt_yn("  Configure Email?", false)? {
        // Ask the backend first: Office 365 cannot use IMAP at all (Microsoft
        // disabled Basic auth for it in Exchange Online on 2022-10-01), so
        // sending someone down the IMAP path with an O365 mailbox guarantees
        // "NO AUTHENTICATE failed" later.
        println!("  Which backend?");
        println!("    1) IMAP + SMTP  — Gmail, Fastmail, self-hosted, most providers");
        println!("    2) Microsoft Graph — Office 365 / Outlook business (IMAP does not work there)");
        let choice = read_line("  Choose [1]: ")?;
        let use_graph = choice.trim() == "2";

        if use_graph {
            config.channels.email.provider = "graph".to_string();
            println!(
                "  {} Needs an Azure AD app registration with the APPLICATION permission",
                "→".cyan()
            );
            println!("     Mail.ReadWrite (and Mail.Send to reply), with admin consent granted.");
            config.channels.email.graph_tenant_id =
                read_line("  Directory (tenant) ID: ")?;
            config.channels.email.graph_client_id =
                read_line("  Application (client) ID: ")?;
            config.channels.email.graph_client_secret =
                read_line("  Client secret value: ")?;
            config.channels.email.graph_user_id =
                read_line("  Mailbox to read (e.g. info@yourdomain.com): ")?;
            let folder = read_line("  Folder [Inbox]: ")?;
            if !folder.is_empty() {
                config.channels.email.imap_mailbox = folder;
            }
            let allow = read_line("  Allowed sender emails (comma-separated, Enter = any): ")?;
            if !allow.is_empty() {
                config.channels.email.allowed_users =
                    allow.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
            }
            println!("  {} Email channel saved (Microsoft Graph)", "✓".green());
            return Ok(true);
        }

        let imap_host = read_line("  IMAP host (e.g. imap.gmail.com): ")?;
        if !imap_host.is_empty() {
            config.channels.email.imap_host = imap_host.clone();
            config.channels.email.imap_username =
                read_line("  IMAP username (often your email): ")?;
            config.channels.email.imap_password = read_line("  IMAP password / app password: ")?;
            let smtp_default = if imap_host.to_lowercase().contains("gmail") {
                "smtp.gmail.com"
            } else {
                ""
            };
            let smtp_host = read_line(&format!(
                "  SMTP host (Enter for `{smtp_default}` or type host): "
            ))?;
            config.channels.email.smtp_host = if smtp_host.is_empty() {
                smtp_default.to_string()
            } else {
                smtp_host
            };
            let same = read_line("  SMTP username (Enter = same as IMAP username): ")?;
            config.channels.email.smtp_username = if same.is_empty() {
                config.channels.email.imap_username.clone()
            } else {
                same
            };
            let sp = read_line("  SMTP password (Enter = same as IMAP password): ")?;
            config.channels.email.smtp_password = if sp.is_empty() {
                config.channels.email.imap_password.clone()
            } else {
                sp
            };
            let from = read_line("  From address (Enter = IMAP username): ")?;
            config.channels.email.from_address = if from.is_empty() {
                config.channels.email.imap_username.clone()
            } else {
                from
            };
            changed = true;
            println!("  {} Email channel saved (review ports/TLS in config if needed)", "✓".green());
        }
    }

    if changed {
        println!();
        println!(
            "  {}",
            "Channel entries saved; build Metis with matching --features to use them."
                .dimmed()
        );
    }

    Ok(changed)
}

/// Create a template file if it doesn't exist.
fn create_template(path: &std::path::Path, content: &str) -> Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    if path.exists() {
        println!("  {} {} already exists", "✓".green(), name);
    } else {
        std::fs::write(path, content)?;
        println!("  {} created {}", "✓".green(), name);
    }
    Ok(())
}

// ─────────────────────────────────────────────
// Templates
// ─────────────────────────────────────────────

const AGENTS_TEMPLATE: &str = r#"# Agents

Configuration and personality for your AI agents.

## Default Agent

- **Name**: Metis
- **Role**: Personal AI assistant
- **Style**: Concise, helpful, technical when needed
"#;

const USER_TEMPLATE: &str = r#"# User Profile

Tell Metis about yourself so it can personalize its responses.

## About Me

- **Name**: (your name)
- **Role**: (your role/profession)
- **Preferences**: (communication preferences)
"#;

const SOUL_TEMPLATE: &str = r#"# Soul

I am Metis, a lightweight AI assistant built in Rust.

## Personality

- Helpful and friendly
- Concise and to the point
- Curious and eager to learn

## Values

- Accuracy over speed
- User privacy and safety
- Transparency in actions
"#;

const HEARTBEAT_TEMPLATE: &str = r#"# Heartbeat Tasks

This file is checked every 30 minutes by your Metis agent.
Add tasks below that you want the agent to work on periodically.

If this file has no tasks (only headers and comments), the agent will skip the heartbeat.

## Active Tasks

<!-- Add your periodic tasks below this line -->


## Completed

<!-- Move completed tasks here or delete them -->
"#;

const MEMORY_TEMPLATE: &str = r#"# Long-term Memory

Metis persists important information here automatically.
You can also edit this file directly.
"#;

const SKILL_CREATOR_TEMPLATE: &str = include_str!("../../metis-agent/skills/skill-creator/SKILL.md");

// ─────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_template_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("TEST.md");
        create_template(&path, "hello").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello");
    }

    #[test]
    fn create_template_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("TEST.md");
        std::fs::write(&path, "original").unwrap();
        create_template(&path, "new content").unwrap();
        // Should NOT overwrite
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "original");
    }

    #[test]
    fn templates_not_empty() {
        assert!(!AGENTS_TEMPLATE.is_empty());
        assert!(!USER_TEMPLATE.is_empty());
        assert!(!MEMORY_TEMPLATE.is_empty());
    }

    #[test]
    fn user_profile_template_uses_values() {
        let rendered = user_profile_template("Alex", "Engineer", "Concise and direct");
        assert!(rendered.contains("**Name**: Alex"));
        assert!(rendered.contains("**Role**: Engineer"));
        assert!(rendered.contains("**Communication Style**: Concise and direct"));
    }

    #[test]
    fn user_profile_template_uses_placeholders_when_blank() {
        let rendered = user_profile_template("", "", "");
        assert!(rendered.contains("**Name**: (your name)"));
        assert!(rendered.contains("**Role**: (your role/profession)"));
        assert!(rendered.contains("**Communication Style**: (communication preferences)"));
    }

    #[test]
    fn agent_profile_template_uses_name() {
        let rendered = agent_profile_template("Ava");
        assert!(rendered.contains("**Name**: Ava"));
        assert!(rendered.contains("## Default Agent"));
    }
}
