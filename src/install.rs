pub mod agy;
pub mod pi;

pub(crate) use pi::pi_extension;

use crate::{config, register};
use anyhow::{Result, bail};
use clap::{Args, ValueEnum};
use dialoguer::{Confirm, MultiSelect};
use std::io::IsTerminal;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Agent {
    AgyCli,
    AgyDesktop,
    Pi,
}

impl Agent {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::AgyCli => "agy-cli",
            Self::AgyDesktop => "agy-desktop",
            Self::Pi => "pi",
        }
    }

    fn mode(self) -> config::Mode {
        match self {
            Self::AgyCli => config::Mode::Cli,
            Self::AgyDesktop => config::Mode::Sidecar,
            Self::Pi => config::Mode::Pi,
        }
    }

    fn installed(self) -> bool {
        match self {
            Self::AgyCli => agy::is_cli_installed(),
            Self::AgyDesktop => agy::is_desktop_installed(),
            Self::Pi => pi::is_installed(),
        }
    }

    fn detected(self) -> bool {
        match self {
            Self::AgyCli => agy::is_cli_detected(),
            Self::AgyDesktop => agy::is_desktop_detected(),
            Self::Pi => pi::is_detected(),
        }
    }
}

pub(crate) fn executable(name: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|dir| {
            let path = dir.join(name);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                path.metadata()
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            }
            #[cfg(not(unix))]
            {
                path.is_file()
            }
        })
    })
}

fn installation_summary(agents: &[Agent], enable_turbo: bool) -> Result<()> {
    println!("\nInstallation summary");
    for agent in agents {
        println!(
            "\n{} {} integration:",
            if agent.installed() {
                "Update"
            } else {
                "Install"
            },
            agent.name()
        );

        if agent.detected() {
            println!("  ✓ agent detected");
        } else {
            println!("  ✗ agent not detected (pre-install)");
        }

        println!(
            "  ✓ action: {}",
            match agent {
                Agent::AgyCli => "install/update the approval hook (~/.gemini/config/hooks.json)",
                Agent::AgyDesktop =>
                    "install/update the approval hook (~/.gemini/config/hooks.json) and Desktop sidecar",
                Agent::Pi => "install/update the approval extension",
            }
        );
        if *agent == Agent::AgyCli && enable_turbo {
            println!(
                "  ! Enable legacy CLI Turbo mode: always-proceed, terminal sandbox off (--enable-turbo)."
            );
        } else if matches!(agent, Agent::AgyCli | Agent::AgyDesktop) {
            println!(
                "  ✓ Auto-approve mode: keeps your Auto/Request-Review preset and Terminal Sandbox intact (emits decision=auto_approve)."
            );
        }
        let settings = config::reviewer_config_for(agent.mode())?;
        let source = settings
            .approver_sources
            .get("provider")
            .map(String::as_str)
            .unwrap_or("default");
        let source = if source == "default" {
            "default".to_owned()
        } else if source.starts_with("ANY_AUTO_") {
            format!("environment override: {source}")
        } else {
            format!("existing configuration: {source}")
        };
        println!(
            "  ✓ approver: {} ({source})",
            settings.approver.provider.as_str()
        );
        if let Some(model) = settings.approver.model() {
            println!("    model: {model}");
        }
        if settings.approver.provider == config::Provider::Jev {
            println!(
                "    probability threshold: {}",
                settings.approver.probability_threshold
            );
        }
    }
    println!(
        "\nExisting reviewer settings are preserved; API credentials are not requested or changed."
    );
    println!("Unselected integrations are left unchanged; this command does not uninstall them.");
    println!("Defaults without overrides: Antigravity CLI/Desktop use agy CLI; Pi uses Pi RPC.");
    println!(
        "Reviewers above reflect the current configuration and environment; the agent's launch environment can override them."
    );
    println!(
        "After installation and agent reload/restart, approval hooks automatically review tool requests."
    );
    println!("Change reviewers: any-auto > Configure approvers, or any-auto config --edit.\n");
    Ok(())
}

#[derive(Args, Debug, Default)]
pub struct Options {
    /// Install all detected agents without prompting.
    #[arg(long, conflicts_with_all = ["agents", "cli_only", "desktop_only", "pi"])]
    auto: bool,
    /// Select agents explicitly; comma-separated or repeated.
    #[arg(long, value_enum, value_delimiter = ',', conflicts_with_all = ["cli_only", "desktop_only", "pi"])]
    agents: Vec<Agent>,
    #[arg(long, conflicts_with_all = ["desktop_only", "pi"])]
    cli_only: bool,
    #[arg(long, conflicts_with = "pi")]
    desktop_only: bool,
    #[arg(long)]
    pi: bool,
    /// Legacy option: switch agy-cli settings.json to Turbo (always-proceed, sandbox off).
    #[arg(long)]
    enable_turbo: bool,
    /// Print selected integrations without writing files (auto-detect by default).
    #[arg(long)]
    dry_run: bool,
}

pub fn run(options: Options) -> Result<()> {
    run_with_interaction(options, std::env::args_os().count() == 2)
}

pub fn wizard() -> Result<()> {
    run_with_interaction(Options::default(), true)
}

fn run_with_interaction(options: Options, interactive: bool) -> Result<()> {
    let all = [Agent::AgyCli, Agent::AgyDesktop, Agent::Pi];
    let mut agents = options.agents;
    if options.cli_only {
        agents.push(Agent::AgyCli);
    }
    if options.desktop_only {
        agents.push(Agent::AgyDesktop);
    }
    if options.pi {
        agents.push(Agent::Pi);
    }
    if interactive {
        if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
            bail!(
                "Bare install requires a terminal. Use install --auto or install --agents agy-cli,agy-desktop,pi."
            );
        }
        let labels: Vec<_> = all
            .iter()
            .map(|agent| {
                format!(
                    "{} ({}, {})",
                    agent.name(),
                    if agent.detected() {
                        "detected"
                    } else {
                        "not detected; pre-install"
                    },
                    if agent.installed() {
                        "installed; select to update"
                    } else {
                        "not installed"
                    }
                )
            })
            .collect();
        println!(
            "Detected agents are selected by default. You may also select undetected agents to pre-install."
        );
        println!("Unselected integrations stay unchanged; selecting none makes no changes.");
        let selected = MultiSelect::new()
            .with_prompt(
                "Install integrations: Up/Down move, Space toggles, Enter continues, Esc cancels",
            )
            .items(&labels)
            .defaults(&all.map(Agent::detected))
            .interact_opt()?;
        let Some(selected) = selected else {
            return Ok(());
        };
        agents = selected.into_iter().map(|i| all[i]).collect();
        if agents.is_empty() {
            println!("No agents selected; nothing changed.");
            return Ok(());
        }
    } else if agents.is_empty() {
        agents = all.into_iter().filter(|agent| agent.detected()).collect();
    }
    if agents.is_empty() {
        bail!("No agents detected. Use install --agents to select an integration explicitly.");
    }
    // Repeated --agents values need only one preview and one registration.
    let agents: Vec<_> = all
        .into_iter()
        .filter(|agent| agents.contains(agent))
        .collect();
    installation_summary(&agents, options.enable_turbo)?;
    let cli = agents.contains(&Agent::AgyCli);
    let desktop = agents.contains(&Agent::AgyDesktop);
    if cli || desktop {
        register::preview(!desktop, !cli, options.enable_turbo)?;
    }
    if agents.contains(&Agent::Pi) {
        println!("Would install {}", pi_extension().display());
    }
    if options.dry_run {
        println!("Dry run: no files changed.");
        return Ok(());
    }
    if interactive
        && !Confirm::new()
            .with_prompt("Apply installation?")
            .default(true)
            .interact()?
    {
        return Ok(());
    }
    if cli || desktop {
        register::register(!desktop, !cli, options.enable_turbo)?;
    }
    if agents.contains(&Agent::Pi) {
        register::register_pi()?;
    }
    println!("\nInstallation complete.");
    if cli {
        println!("  ✓ Antigravity CLI: restart the agent to load the updated approval hook.");
    }
    if desktop {
        println!("  ✓ Antigravity Desktop: restart the app to load the updated approval sidecar.");
    }
    if agents.contains(&Agent::Pi) {
        println!("  ✓ Pi: run /reload or restart Pi to load the updated extension.");
    }
    println!("Check setup: any-auto doctor. Change reviewers: any-auto config --edit.");
    Ok(())
}

pub fn doctor() -> Result<()> {
    for (i, (agent, mode)) in [
        (Agent::AgyCli, config::Mode::Cli),
        (Agent::AgyDesktop, config::Mode::Sidecar),
        (Agent::Pi, config::Mode::Pi),
    ]
    .into_iter()
    .enumerate()
    {
        if i > 0 {
            println!();
        }
        println!("{}:", agent.name());

        if agent.detected() {
            println!("  ✓ agent detected");
        } else {
            println!("  ✗ agent not detected");
        }

        let installed = match agent {
            Agent::AgyCli => agy::is_cli_enabled(),
            Agent::AgyDesktop => agy::is_desktop_enabled(),
            Agent::Pi => pi::is_installed(),
        };
        if installed {
            println!("  ✓ integration installed");
        } else {
            println!("  ✗ integration not installed");
        }

        let settings = config::reviewer_config_for(mode);
        match settings {
            Ok(c) => {
                let available = match c.approver.provider {
                    config::Provider::Pi => executable("pi"),
                    config::Provider::Cli => Agent::AgyCli.detected(),
                    config::Provider::Agentapi => {
                        std::env::var_os("ANTIGRAVITY_LS_ADDRESS").is_some()
                    }
                    config::Provider::Openai | config::Provider::Jev => {
                        !c.approver.api_key().trim().is_empty()
                    }
                };
                if available {
                    println!(
                        "  ✓ approver: {} (locally available)",
                        c.approver.provider.as_str()
                    );
                } else {
                    println!(
                        "  ✗ approver: {} (locally unavailable)",
                        c.approver.provider.as_str()
                    );
                }
            }
            Err(e) => println!("  ✗ configuration error: {e:#}"),
        }

        if agent == Agent::AgyCli {
            agy::print_cli_mode_check();
        }
        if agent == Agent::AgyDesktop {
            agy::print_desktop_check();
        }
    }
    Ok(())
}
