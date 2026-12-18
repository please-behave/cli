use clap::{Parser, Subcommand};

#[derive(Debug, Clone, Copy, Default, clap::ValueEnum)]
pub enum ProgressMode {
    #[default]
    Auto,
    Plain,
    Tty,
}

#[derive(Debug, Parser)]
#[command(
    name = "please",
    version,
    before_help = include_str!("banner.txt").trim_end(),
    about = "Enforce development rules across coding agents and workflows.",
    disable_help_subcommand = true,
    help_template = include_str!("help.txt")
)]
pub struct Cli {
    #[arg(long, global = true, help = "Disable colors")]
    pub no_color: bool,
    #[command(subcommand)]
    pub command: Words,
}
#[derive(Debug, Subcommand)]
pub enum Words {
    /// Initialize a new project configuration once.
    Init,
    /// Validate configuration, refresh imports and synchronize hooks.
    Sync {
        #[arg(long, help = "Approve planned integration changes without prompting")]
        yes: bool,
    },
    #[command(hide = true)]
    PostCommit,
    #[command(hide = true)]
    PostMerge,
    #[command(hide = true)]
    PostRewrite { kind: String },
    #[command(hide = true)]
    PrePush {
        #[arg(last = true)]
        hook_arguments: Vec<std::ffi::OsString>,
    },
    /// Trust a Git repository for imports, or list the trusted ones.
    Trust {
        #[arg(required_unless_present = "list", help = "Git location to trust")]
        repository: Option<String>,
        #[arg(long, requires = "repository", help = "Stop trusting the repository")]
        remove: bool,
        #[arg(
            long,
            conflicts_with_all = ["repository", "remove"],
            help = "List trusted repositories"
        )]
        list: bool,
    },
    /// Execute selected rules and save results.
    Run {
        #[arg(
            long,
            value_enum,
            default_value = "auto",
            help = "Progress display: auto, plain or tty"
        )]
        progress: ProgressMode,
        #[arg(long, help = "Run only deterministic checks, without LLM calls")]
        checks_only: bool,
        #[arg(long, help = "Maximum concurrent checks (default: configuration or 4)")]
        max_parallel: Option<std::num::NonZeroUsize>,
        #[arg(
            long,
            help = "Stop scheduling after a blocking failure or execution error"
        )]
        fail_fast: bool,
        #[arg(long, help = "Run rules at this execution point (default: pre-push)")]
        at: Option<String>,
        #[arg(
            long,
            help = "Show the execution plan without running rules or adapters"
        )]
        plan: bool,
        #[arg(
            long,
            requires = "plan",
            help = "Print the plan or plan errors as JSON"
        )]
        json: bool,
        #[arg(long, hide = true, requires = "git_hook_path", conflicts_with = "plan")]
        git_hook: Option<String>,
        #[arg(long, hide = true, requires = "git_hook")]
        git_hook_path: Option<std::path::PathBuf>,
        #[arg(last = true, hide = true, requires = "git_hook")]
        hook_arguments: Vec<std::ffi::OsString>,
    },
    /// Display the newest saved report without rerunning rules.
    Status {
        #[arg(long, help = "Show full findings and saved output")]
        details: bool,
        #[arg(
            long,
            value_name = "NUMBER",
            help = "Show this saved report instead of the newest"
        )]
        report: Option<u64>,
    },
    /// Publish an attestation from the newest current report.
    #[command(
        after_help = "Set publish.auth in .please/config.toml to api-key (default) or github-oidc. GitHub OIDC requires id-token: write."
    )]
    Publish {
        #[arg(
            long,
            value_name = "URL",
            help = "HTTP or HTTPS origin of the attestation gateway (default: PLEASE_GATEWAY_URL)"
        )]
        gateway_url: Option<String>,
    },
    /// Register committed rules, Rule Sets, deployment targets and policies.
    #[command(
        after_help = "Validates the registration documents, then sends rules, Rule Sets, deployment targets and policies in that order. Without .please/config.toml, it registers only policies from origin. Sending requires GitHub OIDC with id-token: write."
    )]
    Register {
        #[arg(
            long,
            value_name = "URL",
            required_unless_present = "dry_run",
            help = "HTTP or HTTPS origin of the gateway"
        )]
        gateway_url: Option<String>,
        #[arg(
            long,
            help = "Validate the registrations of the current commit without sending them"
        )]
        dry_run: bool,
    },
    /// Report a fact to the gateway.
    Record {
        #[command(subcommand)]
        fact: Fact,
    },
    /// Show help.
    Help,
}

#[derive(Debug, Subcommand)]
pub enum Fact {
    /// Record the commit associated with a release version.
    Release {
        #[arg(long, value_name = "URL", help = "HTTP or HTTPS origin of the gateway")]
        gateway_url: String,
        #[arg(long, help = "Version assigned by the release workflow")]
        version: String,
        #[arg(
            long,
            value_name = "SHA",
            help = "Full Git object ID (default: HEAD commit)"
        )]
        commit: Option<String>,
    },
    /// Report which version or commit was deployed to a target.
    #[command(group(clap::ArgGroup::new("revision").required(true).args(["version", "commit"])))]
    Deployment {
        #[arg(long, value_name = "URL", help = "HTTP or HTTPS origin of the gateway")]
        gateway_url: String,
        #[arg(long, help = "Registered deployment target name")]
        target: String,
        #[arg(
            long,
            value_name = "IDENTITY",
            help = "Deployed repository identity or Git URL"
        )]
        repository: String,
        #[arg(long, help = "Deployed release version")]
        version: Option<String>,
        #[arg(long, value_name = "SHA", help = "Deployed full Git object ID")]
        commit: Option<String>,
    },
}
