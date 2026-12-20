mod claude;
mod clean;
mod detect;
mod diagnostics;
mod doctor;
mod format_defaults;
mod frameworks;
pub use frameworks::SERVER_RENDERED_FRAMEWORKS;
mod fs;
mod generator;
pub mod http;
mod install_stamp;
mod mise;
mod paths;
mod pkg;
mod port;
mod registry_cache;
mod source;
mod static_site;
mod storage;
mod tags;
mod toolchain_registry;
mod toolchains;

pub use claude::generate_claude_md;
pub use clean::{
    CleanReport, CleanTarget, CleanTargetKind, delete_targets, format_size, plan_clean,
};
pub use detect::{
    DetectedToolchain, MonorepoConfig, detect_monorepo, detect_package_manager, detect_toolchains,
    pm_install_cmd, strip_jsonc,
};
pub use diagnostics::{Diagnostic, parse_cargo_diagnostics};
pub use doctor::{DoctorReport, run_doctor};
pub use fs::DetectorFilesystem;
pub use generator::{generate, generate_merged};
pub use install_stamp::{
    InstallRequest, begin_install, install_is_current, install_is_trackable, record_install,
};
pub use mise::{
    ask_mise, ensure_mise, install_global_tool, mise_bin_paths, mise_install_is_noop, mise_on_path,
    trust,
};
pub use paths::{canonicalize, find_node_modules_bin_paths};
pub use port::{
    connect_local, detect_dev_port, find_active_listener, framework_default_port,
    is_port_listening, parse_port_from_dev_command,
};
pub use registry_cache::{CachedPayload, load_cached};
pub use source::{Host, InitSource, RemoteSource, archive_url, classify, parse_remote};
pub use static_site::{
    STATIC_DEV_PORT, STATIC_HTML_SLUG, STATIC_SERVE_DEV_CMD, has_index_html,
    primary_output_directory, resolve_preview_root, static_prebuild_ready,
};
pub use storage::{
    StateSnapshot, StoredToolchain, compute_input_hash, ensure_gitignored, inputs_unchanged,
    mise_config_path, read_latest_snapshot, read_latest_state, state_path, write_state,
};
pub use tags::{Tag, TagCategory, detect_tags};
pub use toolchain_registry::{
    RegistryDetectionCriteria, RegistryDetector, RegistryFrameworkSpec, RegistryLifecycleCommands,
    cache_path, convert_to_framework, framework_to_spec, get_frameworks, load_frameworks_registry,
    parse_registry_toml, refresh_registry_cache,
};
