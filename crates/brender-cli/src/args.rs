use std::path::PathBuf;

use brender_client::Overwrite;
use brender_protocol::{
    client::{Provider, SpendGroup},
    types::{
        Camera, Dimension, Gpu, JobId, KeyId, Label, NanoUsd, OperationId, PoolId, Positive,
        ProjectId, Region, Samples, SessionId, Sha256,
    },
    wire::{ImageFormat, RenderSettingsIn},
};
use clap::{Args, Parser, Subcommand, ValueEnum, builder::TypedValueParser};

use crate::{commands::admin::parse_usd, frames::Frames};

#[derive(Parser)]
#[command(
    name = "brender",
    version,
    next_help_heading = "Global Options",
    about = "Send Blender scenes to a render service and fetch the frames",
    after_help = "Set BRENDER_API_URL and BRENDER_API_KEY or BRENDER_API_KEY_FILE.\nExit codes: 0 success, 1 failed or refused, 2 unavailable or timed out, 3 usage, configuration or authentication, 5 outcome unknown, 130 interrupted, 143 terminated (MCP on Unix)."
)]
pub struct Cli {
    #[arg(long, global = true, help = "Read a specific brender.toml")]
    pub config: Option<String>,
    #[arg(long, global = true, help = "Override the service URL")]
    pub api_url: Option<String>,
    #[command(flatten)]
    pub output: Output,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Args)]
pub struct Output {
    #[arg(long, global = true, help = "Print pretty JSON")]
    pub json: bool,
    #[arg(
        long,
        global = true,
        help = "Print one line of JSON without null fields"
    )]
    pub compact: bool,
    #[arg(short, long, global = true, help = "Suppress progress messages")]
    pub quiet: bool,
}

#[derive(Subcommand)]
pub enum Command {
    #[command(about = "Serve MCP over stdin and stdout", defer(mcp_help))]
    Mcp,
    #[command(about = "Run the render service API (local SQLite or cloud Firestore/GCS)")]
    Server(ServerArgs),
    #[command(about = "Bootstrap and run a ready-to-use local render server")]
    Up(UpArgs),
    #[command(subcommand, about = "Run or pause this Mac's Metal pool")]
    Host(Host),
    #[command(subcommand, about = "Run a worker with scoped credentials")]
    Worker(Worker),
    #[command(flatten)]
    Client(Box<ClientCommand>),
}

#[derive(Args)]
pub struct ServerArgs {
    #[arg(long, value_name = "FILE", help = "Path to a settings TOML file")]
    pub settings: Option<PathBuf>,
    #[arg(long, help = "Begin an empty SQLite service")]
    pub new: bool,
    #[arg(
        long,
        value_name = "HOST:PORT",
        help = "Override the TCP listen address"
    )]
    pub listen: Option<String>,
}

#[derive(Args)]
pub struct UpArgs {
    #[arg(long, default_value = "mac-1", help = "Metal pool ID")]
    pub pool: PoolId,
    #[arg(long, help = "TCP listen port (defaults to 8680)")]
    pub port: Option<u16>,
    #[arg(
        long,
        value_name = "DIR",
        help = "Directory for settings, SQLite DB, blobs and keys"
    )]
    pub data_dir: Option<PathBuf>,
    #[arg(
        long,
        value_name = "URL",
        help = "Public URL advertised to hosts and clients"
    )]
    pub public_url: Option<String>,
}

#[derive(Args)]
pub struct LocalPool {
    #[arg(long, help = "Metal pool ID")]
    pub pool: PoolId,
    #[arg(long, help = "Private host state directory")]
    pub state_dir: Option<PathBuf>,
}

#[derive(Subcommand)]
pub enum Host {
    #[command(about = "Connect this Apple Silicon Mac to the service")]
    Run {
        #[command(flatten)]
        local: LocalPool,
        #[arg(long, help = "Path to Blender.app")]
        blender_app: Option<PathBuf>,
        #[arg(long, help = "External brender_runner directory or its parent")]
        runner: Option<PathBuf>,
        #[arg(long, help = "Also prevent idle sleep while waiting for work")]
        keep_awake: bool,
        #[arg(
            long,
            value_name = "PATH",
            help = "Pause accepting new work while this regular file exists"
        )]
        pause_file: Option<PathBuf>,
    },
    #[command(about = "Stop accepting new work locally without interrupting a render")]
    Pause(LocalPool),
    #[command(about = "Accept new work locally again")]
    Resume(LocalPool),
}

#[derive(Subcommand)]
pub enum Worker {
    #[command(about = "Start the container worker")]
    Run,
    #[command(about = "Start the sandboxed macOS Metal worker")]
    Metal,
}

fn mcp_help(command: clap::Command) -> clap::Command {
    command.mut_args(|arg| match arg.get_id().as_str() {
        "json" | "compact" | "quiet" => arg.hide(true),
        _ => arg,
    })
}

#[derive(Subcommand)]
pub enum ClientCommand {
    #[command(about = "List pools in service order with availability and prices")]
    Pools,
    #[command(about = "Show fleet hosts, workers and active work")]
    Ps {
        #[arg(
            long,
            help = "Stream updates (one JSON object per line with --json or --compact)"
        )]
        watch: bool,
    },
    #[command(about = "Check client configuration and service readiness")]
    Doctor {
        #[arg(long, help = "Skip network checks")]
        offline: bool,
    },
    #[command(about = "Show spend totals, ledger lines, or actual bill reconciliation")]
    Spend(Spend),
    #[command(about = "Create a private brender.toml and show MCP configuration")]
    Init(Init),
    #[command(flatten)]
    Job(Job),
    #[command(subcommand, about = "Manage projects, keys, limits, pause and images")]
    Admin(Admin),
    #[command(subcommand, about = "Upload or inspect a scene")]
    Scene(Scene),
    #[command(subcommand, about = "Work with an interactive Blender session")]
    Session(Session),
}

#[derive(Clone, Copy, ValueEnum)]
pub enum SpendGroupArg {
    Day,
    Month,
    Project,
    Job,
    Session,
    Label,
    Pool,
    Gpu,
}

impl From<SpendGroupArg> for SpendGroup {
    fn from(value: SpendGroupArg) -> Self {
        match value {
            SpendGroupArg::Day => Self::Day,
            SpendGroupArg::Month => Self::Month,
            SpendGroupArg::Project => Self::Project,
            SpendGroupArg::Job => Self::Job,
            SpendGroupArg::Session => Self::Session,
            SpendGroupArg::Label => Self::Label,
            SpendGroupArg::Pool => Self::Pool,
            SpendGroupArg::Gpu => Self::Gpu,
        }
    }
}

#[derive(Args)]
pub struct Spend {
    #[arg(
        long = "from",
        value_name = "YYYY-MM-DD",
        value_parser = parse_day,
        help = "First day to include"
    )]
    pub first_day: Option<String>,
    #[arg(
        long = "to",
        value_name = "YYYY-MM-DD",
        value_parser = parse_day,
        help = "Last day to include"
    )]
    pub last_day: Option<String>,
    #[arg(
        long,
        value_enum,
        conflicts_with_all = ["lines", "actual"],
        help = "Group spend totals (day, month, project, job, session, label, pool, or gpu)"
    )]
    pub by: Option<SpendGroupArg>,
    #[arg(
        long,
        conflicts_with = "actual",
        help = "Show raw ledger entries and corrections"
    )]
    pub lines: bool,
    #[arg(
        long,
        help = "Compare ledger against the actual provider bill (requires admin key)"
    )]
    pub actual: bool,
}

fn parse_day(text: &str) -> Result<String, &'static str> {
    let bytes = text.as_bytes();
    if bytes.len() != 10 || bytes.get(4) != Some(&b'-') || bytes.get(7) != Some(&b'-') {
        return Err("expected YYYY-MM-DD");
    }
    let year_s = text.get(..4).ok_or("expected YYYY-MM-DD")?;
    let month_s = text.get(5..7).ok_or("expected YYYY-MM-DD")?;
    let day_s = text.get(8..10).ok_or("expected YYYY-MM-DD")?;
    if !year_s.bytes().all(|b| b.is_ascii_digit())
        || !month_s.bytes().all(|b| b.is_ascii_digit())
        || !day_s.bytes().all(|b| b.is_ascii_digit())
    {
        return Err("expected YYYY-MM-DD");
    }
    let year: u32 = year_s.parse().map_err(|_| "expected YYYY-MM-DD")?;
    let month: u32 = month_s.parse().map_err(|_| "expected YYYY-MM-DD")?;
    let day: u32 = day_s.parse().map_err(|_| "expected YYYY-MM-DD")?;
    let leap = (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400);
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return Err("invalid month in YYYY-MM-DD"),
    };
    if !(1..=max_day).contains(&day) {
        return Err("invalid day in YYYY-MM-DD");
    }
    Ok(text.to_owned())
}

#[derive(Args)]
pub struct Init {
    #[arg(long, help = "Reference a private API key file (mode 0600)")]
    pub key_file: Option<PathBuf>,
    #[arg(long, help = "Placement to use when --on is omitted")]
    pub default_target: Option<String>,
    #[arg(
        long,
        help = "Write the config here instead of the user config directory"
    )]
    pub output: Option<PathBuf>,
    #[arg(long, help = "Preview the setup without writing files")]
    pub dry_run: bool,
    #[arg(long, help = "Replace an existing config")]
    pub force: bool,
}

#[derive(Subcommand)]
pub enum Job {
    #[command(about = "Render frames from a packed or stored scene")]
    Submit(Submit),
    #[command(about = "Inspect a job")]
    Status { job_id: JobId },
    #[command(about = "Wait for a job and optionally fetch frames")]
    Wait {
        job_id: JobId,
        #[arg(
            long,
            value_name = "SECONDS",
            help = "Stop waiting after this long, leaving the job running"
        )]
        timeout: Option<u64>,
        #[arg(long, value_name = "DIR", value_parser = utf8_path, help = "Download completed frames")]
        to: Option<PathBuf>,
        #[arg(long, action = clap::ArgAction::SetTrue, value_parser = overwrite_parser(), requires = "to", help = "Replace existing frames")]
        overwrite: Overwrite,
    },
    #[command(about = "Fetch and verify completed frames")]
    Download {
        job_id: JobId,
        #[arg(long, value_name = "DIR", value_parser = utf8_path, help = "Destination directory")]
        to: PathBuf,
        #[arg(long, action = clap::ArgAction::SetTrue, value_parser = overwrite_parser(), help = "Replace existing frames")]
        overwrite: Overwrite,
    },
    #[command(about = "Stop a job, keeping completed frames")]
    Cancel { job_id: JobId },
    #[command(about = "Retry unfinished frames, keeping the original placement by default")]
    Retry {
        job_id: JobId,
        #[command(flatten)]
        create: Create,
    },
}

#[derive(Args)]
pub struct Submit {
    #[arg(help = "Packed .blend file or stored scene SHA-256")]
    pub scene: PathBuf,
    #[command(flatten)]
    pub create: Create,
    #[arg(
        long,
        default_value = "1",
        help = "Frames or inclusive ranges, e.g. 1,3,5-8"
    )]
    pub frames: Frames,
    #[arg(long, value_name = "WxH", value_parser = resolution, help = "Override scene dimensions")]
    pub resolution: Option<Resolution>,
    #[arg(long, help = "Override scene samples")]
    pub samples: Option<Samples>,
    #[arg(long, default_value = "png", value_parser = image_format, help = "Output format (png, jpg, webp, or exr)")]
    pub format: ImageFormat,
    #[arg(long, help = "Override the scene camera")]
    pub camera: Option<Camera>,
    #[arg(long, help = "Trust and enable scripts embedded in the scene")]
    pub allow_scripts: bool,
    #[arg(long, help = "Wait for the job to finish")]
    pub wait: bool,
    #[arg(
        long,
        requires = "wait",
        value_name = "SECONDS",
        help = "Limit the wait without cancelling the job"
    )]
    pub timeout: Option<u64>,
    #[arg(
        long,
        requires = "wait",
        value_name = "DIR",
        value_parser = utf8_path, help = "Download completed frames after waiting"
    )]
    pub to: Option<PathBuf>,
    #[arg(long, action = clap::ArgAction::SetTrue, value_parser = overwrite_parser(), requires = "to", help = "Replace existing frames")]
    pub overwrite: Overwrite,
}

#[derive(Args)]
pub struct Create {
    #[arg(long, value_name = "TEXT", value_parser = idempotency_key, help = "Reuse this key when repeating the same request")]
    pub idempotency_key: Option<String>,
    #[command(flatten)]
    pub target: Target,
}

#[derive(Args)]
pub struct Target {
    #[arg(long, conflicts_with_all = ["pool", "provider", "region", "gpu", "auto"], help = "Preset, pool, provider, GPU, provider/GPU (gcp/l4) or provider/region/GPU")]
    pub on: Option<String>,
    #[arg(long, conflicts_with_all = ["provider", "region", "gpu", "auto"], help = "Exact pool ID")]
    pub pool: Option<PoolId>,
    #[arg(long, conflicts_with = "auto", help = "Provider (local, gcp or aws)")]
    pub provider: Option<Provider>,
    #[arg(long, conflicts_with = "auto", help = "Provider region")]
    pub region: Option<Region>,
    #[arg(long, conflicts_with = "auto", help = "GPU model")]
    pub gpu: Option<Gpu>,
    #[arg(long, help = "Use the service's default priority order")]
    pub auto: bool,
}

#[derive(Subcommand)]
pub enum Admin {
    #[command(about = "Show limits, pools and workers")]
    Status,
    #[command(subcommand, about = "Manage projects")]
    Projects(AdminProjects),
    #[command(subcommand, about = "Manage API keys")]
    Keys(AdminKeys),
    #[command(subcommand, about = "Manage worker images")]
    Images(AdminImages),
    #[command(about = "Set daily and monthly spend limits")]
    Limits {
        #[arg(long, value_name = "USD", value_parser = parse_usd, help = "Daily limit in USD")]
        daily: NanoUsd,
        #[arg(long, value_name = "USD", value_parser = parse_usd, help = "Monthly limit in USD")]
        monthly: NanoUsd,
        #[arg(long, help = "Apply even if waiting work would end")]
        even_if_work_ends: bool,
    },
    #[command(about = "Stop launching new workers")]
    Pause {
        #[arg(long, help = "Also stop currently running workers")]
        now: bool,
    },
    #[command(about = "Resume launching workers")]
    Resume,
}

#[derive(Subcommand)]
pub enum AdminProjects {
    #[command(about = "List all projects")]
    List,
    #[command(about = "Create a project")]
    Create {
        #[arg(help = "Project ID")]
        project: ProjectId,
        #[arg(long, help = "Display name")]
        name: String,
    },
    #[command(about = "Set a project's preferred pool order")]
    Pools {
        #[arg(help = "Project ID")]
        project: ProjectId,
        #[arg(help = "Comma-separated pool IDs, or empty string to clear")]
        pools: String,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub enum KeyScope {
    Render,
    Session,
}

#[derive(Subcommand)]
pub enum AdminKeys {
    #[command(about = "List all keys without secrets")]
    List,
    #[command(about = "Create an API key and save it to a private file")]
    Create {
        #[arg(long, conflicts_with_all = ["admin", "view", "host_pool"], help = "Project ID")]
        project: Option<ProjectId>,
        #[arg(long, conflicts_with_all = ["project", "view", "host_pool"], help = "Create an admin key")]
        admin: bool,
        #[arg(long, conflicts_with_all = ["project", "admin", "host_pool"], help = "Create a read-only view key")]
        view: bool,
        #[arg(long, conflicts_with_all = ["project", "admin", "view"], help = "Create a Metal host key for this pool")]
        host_pool: Option<PoolId>,
        #[arg(long, num_args = 1.., help = "Scopes for a project key")]
        scopes: Vec<KeyScope>,
        #[arg(
            long,
            value_name = "FILE",
            help = "Destination path for the new private key"
        )]
        save_to: PathBuf,
    },
    #[command(about = "Revoke a key permanently")]
    Revoke {
        #[arg(help = "Key ID")]
        key: KeyId,
    },
}

#[derive(Subcommand)]
pub enum AdminImages {
    #[command(about = "Make a local or Metal worker image the default of a pool")]
    Use {
        #[arg(help = "Container image (omit for a Metal pool)")]
        image: Option<String>,
        #[arg(long, help = "Pool ID")]
        pool: PoolId,
    },
}

#[derive(Subcommand)]
pub enum Scene {
    #[command(about = "Upload a packed .blend")]
    Upload { scene: PathBuf },
    #[command(about = "Check a stored scene by content hash")]
    Status { sha256: Sha256 },
    #[command(about = "Download and verify a stored scene")]
    Download {
        sha256: Sha256,
        #[arg(long, value_name = "FILE", value_parser = utf8_path, help = "Save the .blend here")]
        to: PathBuf,
        #[arg(long, action = clap::ArgAction::SetTrue, value_parser = overwrite_parser(), help = "Replace an existing .blend")]
        overwrite: Overwrite,
    },
}

#[derive(Subcommand)]
pub enum Session {
    #[command(about = "Open a packed or stored scene in a new session")]
    Start(Start),
    #[command(about = "Run Python and optionally render a preview")]
    Run(Run),
    #[command(about = "Save the open scene as a new version")]
    Save {
        session_id: SessionId,
        #[arg(long, default_value = "1", help = "Last confirmed session generation")]
        generation: Positive,
        #[arg(
            long,
            value_name = "OP_ID",
            help = "Reuse this command ID for the same save"
        )]
        id: Option<OperationId>,
    },
    #[command(about = "Wait for a command and recover its output and pictures")]
    Result {
        session_id: SessionId,
        command: OperationId,
        #[arg(long, value_name = "DIR", value_parser = utf8_path, help = "Picture directory (defaults to the session ID)")]
        to: Option<PathBuf>,
    },
    #[command(about = "List open sessions")]
    List,
    #[command(about = "Inspect a session or list open sessions")]
    Status { session_id: Option<SessionId> },
    #[command(about = "Stop a session and optionally fetch its last save")]
    Stop {
        session_id: SessionId,
        #[arg(
            long,
            value_name = "FILE",
            value_parser = utf8_path, help = "Download the last confirmed .blend here"
        )]
        download_to: Option<PathBuf>,
        #[arg(long, action = clap::ArgAction::SetTrue, value_parser = overwrite_parser(), requires = "download_to", help = "Replace an existing .blend")]
        overwrite: Overwrite,
    },
}

#[derive(Args)]
pub struct Start {
    #[arg(
        required_unless_present = "blank",
        help = "Packed .blend file or stored scene SHA-256"
    )]
    pub scene: Option<PathBuf>,
    #[arg(
        long,
        conflicts_with = "scene",
        help = "Start from a built-in empty Cycles scene"
    )]
    pub blank: bool,
    #[command(flatten)]
    pub create: Create,
    #[arg(long, help = "Limit total session time in minutes")]
    pub minutes: Option<Positive>,
    #[arg(long, help = "Label the session")]
    pub label: Option<Label>,
    #[arg(long, help = "Return as soon as the session is created")]
    pub no_wait: bool,
    #[arg(long, help = "Trust and enable scripts embedded in the scene")]
    pub allow_scripts: bool,
}

#[derive(Args)]
pub struct Run {
    pub session_id: SessionId,
    #[arg(
        long,
        required_unless_present_any = ["code_file", "render"],
        conflicts_with = "code_file",
        help = "Python source"
    )]
    pub code: Option<String>,
    #[arg(long, help = "Read Python source from a UTF-8 file")]
    pub code_file: Option<PathBuf>,
    #[arg(long, default_value = "1", help = "Last confirmed session generation")]
    pub generation: Positive,
    #[arg(
        long,
        value_name = "OP_ID",
        help = "Reuse this command ID for the same run"
    )]
    pub id: Option<OperationId>,
    #[arg(long, visible_alias = "preview-frame", value_name = "FRAMES", value_parser = preview, help = "Render frames after the code, e.g. 1,5-8")]
    pub render: Option<Frames>,
    #[arg(long, requires = "render", help = "Override the preview camera")]
    pub camera: Option<Camera>,
    #[arg(long, value_name = "DIR", value_parser = utf8_path, help = "Picture directory (defaults to the session ID)")]
    pub to: Option<PathBuf>,
    #[arg(long, requires = "render", value_name = "WxH", value_parser = resolution, help = "Preview dimensions")]
    pub resolution: Option<Resolution>,
    #[arg(long, requires = "render", help = "Preview samples")]
    pub samples: Option<Samples>,
    #[arg(long, requires = "render", value_parser = preview_format, help = "Preview format (png, jpg, or webp)")]
    pub format: Option<ImageFormat>,
}

fn utf8_path(path: &str) -> Result<PathBuf, &'static str> {
    if path.is_empty() {
        return Err("expected a path");
    }
    Ok(path.into())
}

fn preview(spec: &str) -> Result<Frames, String> {
    let frames: Frames = spec.parse()?;
    if frames.0.len() > brender_protocol::MAX_PREVIEW_FRAMES {
        return Err(format!(
            "at most {} preview frames",
            brender_protocol::MAX_PREVIEW_FRAMES
        ));
    }
    Ok(frames)
}

fn idempotency_key(key: &str) -> Result<String, &'static str> {
    const MAX_KEY_LENGTH: usize = 128;
    if (1..=MAX_KEY_LENGTH).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_graphic()) {
        Ok(key.to_owned())
    } else {
        Err("expected 1 to 128 visible ASCII characters")
    }
}

fn overwrite_parser() -> impl TypedValueParser<Value = Overwrite> {
    clap::builder::BoolValueParser::new().map(|replace| {
        if replace {
            Overwrite::Replace
        } else {
            Overwrite::Refuse
        }
    })
}

fn image_format(name: &str) -> Result<ImageFormat, &'static str> {
    match name.to_ascii_lowercase().as_str() {
        "png" => Ok(ImageFormat::Png),
        "jpg" | "jpeg" => Ok(ImageFormat::Jpeg),
        "webp" => Ok(ImageFormat::Webp),
        "exr" => Ok(ImageFormat::Exr),
        _ => Err("expected png, jpg, webp, or exr"),
    }
}

fn preview_format(name: &str) -> Result<ImageFormat, &'static str> {
    match name.to_ascii_lowercase().as_str() {
        "png" => Ok(ImageFormat::Png),
        "jpg" | "jpeg" => Ok(ImageFormat::Jpeg),
        "webp" => Ok(ImageFormat::Webp),
        "exr" => Err(
            "exr is only supported for batch renders (use 'brender submit --format exr'); previews support png, jpg, or webp",
        ),
        _ => Err("expected png, jpg, or webp"),
    }
}

type Resolution = (Dimension, Dimension);

fn resolution(text: &str) -> Result<Resolution, &'static str> {
    let (width, height) = text.split_once('x').ok_or("expected WIDTHxHEIGHT")?;
    Ok((width.parse()?, height.parse()?))
}

pub fn render(size: Option<Resolution>, samples: Option<Samples>) -> RenderSettingsIn {
    let (width, height) = size.unzip();
    RenderSettingsIn {
        width,
        height,
        samples,
        ..Default::default()
    }
}
