use crate::{
    client::fleet::{HostStatus, WorkerActivityState},
    client::{CommandState, JobState, PoolStatus, Provider, SessionState, WaitingReason},
    wire::{CommandKind, FailureReason, ImageFormat},
    worker::EndReason,
};
use std::{fmt, str::FromStr};

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid {0}")]
pub struct ParseWireError(&'static str);

macro_rules! wire_names {
    ($name:ident, $test:ident, $($variant:ident => $wire:literal),+ $(,)?) => {
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(match self { $(Self::$variant => $wire,)+ })
            }
        }

        impl FromStr for $name {
            type Err = ParseWireError;
            fn from_str(value: &str) -> Result<Self, Self::Err> {
                match value {
                    $($wire => Ok(Self::$variant),)+
                    _ => Err(ParseWireError(stringify!($name))),
                }
            }
        }
        #[test]
        fn $test() -> Result<(), Box<dyn std::error::Error>> {
            for value in [$($name::$variant),+] {
                let text = value.to_string();
                assert_eq!(serde_json::to_value(value)?, text);
                assert_eq!(text.parse::<$name>()?, value);
            }
            assert_eq!("?".parse::<$name>(),Err(ParseWireError(stringify!($name))));
            Ok(())
        }
    };
}

wire_names!(HostStatus, host_status_matches_serde,
    Online => "online",
    Paused => "paused",
    Draining => "draining",
    Offline => "offline",
);

wire_names!(WorkerActivityState, worker_activity_state_matches_serde,
    Starting => "starting",
    Idle => "idle",
    Rendering => "rendering",
    SessionReady => "session_ready",
    SessionBusy => "session_busy",
    Stopping => "stopping",
);

wire_names!(Provider, provider_matches_serde,
    Local => "local",
    Gcp => "gcp",
    Aws => "aws",
);

wire_names!(CommandState, command_state_matches_serde,
    Pending => "pending",
    Running => "running",
    Done => "done",
    Failed => "failed",
    Interrupted => "interrupted",
    Cancelled => "cancelled",
);

wire_names!(PoolStatus, pool_status_matches_serde,
    Ready => "ready",
    Busy => "busy",
    Full => "full",
    Offline => "offline",
    Paused => "paused",
    VcpuBlocked => "vcpu_blocked",
    Backoff => "backoff",
    NoImage => "no_image",
    Disabled => "disabled",
);

wire_names!(WaitingReason, waiting_reason_matches_serde,
    DailyLimit => "daily_limit",
    MonthlyLimit => "monthly_limit",
    WaitingForCapacity => "waiting_for_capacity",
    Paused => "paused",
);

wire_names!(JobState, job_state_matches_serde,
    Creating => "creating",
    Queued => "queued",
    Running => "running",
    Finalising => "finalising",
    Succeeded => "succeeded",
    Failed => "failed",
    Cancelled => "cancelled",
);

wire_names!(SessionState, session_state_matches_serde,
    Waiting => "waiting",
    Starting => "starting",
    Ready => "ready",
    Busy => "busy",
    Ended => "ended",
    Lost => "lost",
    Refused => "refused",
);

wire_names!(EndReason, end_reason_matches_serde,
    NoWork => "no_work",
    JobEnded => "job_ended",
    Yielded => "yielded",
    TimeLimit => "time_limit",
    Maintenance => "maintenance",
    SceneFailed => "scene_failed",
    Crashed => "crashed",
    Idle => "idle",
    Stopped => "stopped",
    Paused => "paused",
    Lost => "lost",
    NeverRegistered => "never_registered",
    StartTimeout => "start_timeout",
    LaunchRefused => "launch_refused",
    Abandoned => "abandoned",
);

wire_names!(ImageFormat, image_format_matches_serde,
    Png => "png",
    Jpeg => "jpeg",
    Webp => "webp",
    Exr => "exr",
);

wire_names!(CommandKind, command_kind_matches_serde,
    Run => "run",
    Save => "save",
);

wire_names!(FailureReason, failure_reason_matches_serde,
    FramesFailed => "frames_failed",
    NoProgress => "no_progress",
    LimitTooSmall => "limit_too_small",
    SceneCorrupt => "scene_corrupt",
    SceneUnreadable => "scene_unreadable",
    FilesMissing => "files_missing",
    ScriptsBlocked => "scripts_blocked",
    GpuInactive => "gpu_inactive",
    SettingsInvalid => "settings_invalid",
    WrongEngine => "wrong_engine",
    SceneUnsupported => "scene_unsupported",
);
