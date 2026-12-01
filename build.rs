#[cfg(feature = "ps5-remote-play")]
use std::path::Path;
use std::path::PathBuf;
#[cfg(feature = "ps5-remote-play")]
use std::process::Command;

#[cfg(feature = "ps5-remote-play")]
const CHIAKI_REPO: &str = "https://github.com/streetpea/chiaki-ng.git";
#[cfg(feature = "ps5-remote-play")]
const CHIAKI_TAG: &str = "v1.10.1";
#[cfg(feature = "ps5-remote-play")]
const CHIAKI_COMMIT: &str = "f30da0aaeb96fc0026cc03683153f682352e7d7c";

#[cfg(feature = "ps5-remote-play")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum CurlMode {
    SystemWss,
    BundledSubmodule,
}

#[cfg(feature = "ps5-remote-play")]
impl CurlMode {
    fn uses_system_curl(self) -> bool {
        matches!(self, Self::SystemWss)
    }

    fn cmake_flag(self) -> &'static str {
        match self {
            Self::SystemWss => "-DCHIAKI_USE_SYSTEM_CURL=ON",
            Self::BundledSubmodule => "-DCHIAKI_USE_SYSTEM_CURL=OFF",
        }
    }
}

#[cfg(feature = "ps5-remote-play")]
#[derive(Clone, Copy)]
struct ChiakiRepoSpec {
    repo_url: &'static str,
    tag: &'static str,
    commit: &'static str,
}

#[cfg(feature = "ps5-remote-play")]
struct ChiakiPaths {
    src_dir: PathBuf,
    build_dir: PathBuf,
    stamp_path: PathBuf,
    libchiaki_a: PathBuf,
    is_managed_cache: bool,
}

#[cfg(feature = "ps5-remote-play")]
struct SourcePatch {
    marker: &'static str,
    old: &'static str,
    new: &'static str,
}

#[cfg(feature = "ps5-remote-play")]
#[derive(Clone, Copy)]
enum PatchStrictness {
    Strict,
    BestEffort,
}

fn main() {
    emit_bridge_rerun_directives();
    let include_paths = probe_bridge_include_paths();
    compile_pipewire_bridge(&include_paths);
    emit_bridge_link_libs();

    #[cfg(feature = "ps5-remote-play")]
    build_ps5_chiaki_bridge();
}

fn emit_bridge_rerun_directives() {
    let files = [
        "src/steam_deck/window.c",
        "src/steam_deck/capture.c",
        "src/gamescope/pipewire_dma.c",
        "src/gamescope/pipewire_dma.h",
        "src/gamescope/x11_cursor.c",
        "src/gamescope/x11_cursor.h",
    ];
    files
        .iter()
        .for_each(|file| println!("cargo:rerun-if-changed={file}"));
}

fn probe_bridge_include_paths() -> Vec<PathBuf> {
    let pw = pkg_config::Config::new()
        .atleast_version("0.3")
        .probe("libpipewire-0.3")
        .expect("Failed to find libpipewire-0.3 via pkg-config");
    emit_pipewire_header_reruns(&pw.include_paths);

    let libs = [
        ("x11", "libX11"),
        ("xcb", "libxcb"),
        ("xfixes", "libXfixes"),
    ];
    let other_includes = libs.iter().flat_map(|(pkg, label)| {
        pkg_config::Config::new()
            .probe(pkg)
            .unwrap_or_else(|e| panic!("Failed to find {label} via pkg-config: {e}"))
            .include_paths
    });

    pw.include_paths.into_iter().chain(other_includes).collect()
}

fn emit_pipewire_header_reruns(include_paths: &[PathBuf]) {
    include_paths
        .iter()
        .map(|inc| inc.join("pipewire/version.h"))
        .filter(|header| header.is_file())
        .for_each(|header| println!("cargo:rerun-if-changed={}", header.display()));
}

fn compile_pipewire_bridge(include_paths: &[PathBuf]) {
    let mut build = cc::Build::new();
    build
        .file("src/gamescope/pipewire_dma.c")
        .file("src/gamescope/x11_cursor.c")
        .file("src/steam_deck/window.c")
        .file("src/steam_deck/capture.c")
        .include("src/gamescope");
    include_paths.iter().for_each(|inc| {
        build.include(inc);
    });
    build.compile("pipewire_dma_bridge");
}

fn emit_bridge_link_libs() {
    ["pipewire-0.3", "X11", "xcb", "Xfixes"]
        .iter()
        .for_each(|lib| println!("cargo:rustc-link-lib={lib}"));
}

#[cfg(feature = "ps5-remote-play")]
fn build_ps5_chiaki_bridge() {
    emit_chiaki_rerun_directives();
    let paths = resolve_chiaki_paths();
    let curl_mode = detect_curl_mode();
    let desired_stamp = format!(
        "{CHIAKI_COMMIT}:sys_curl={}:audio_fix=2",
        curl_mode.uses_system_curl()
    );

    if !is_chiaki_cache_fresh(&paths, &desired_stamp) {
        let spec = ChiakiRepoSpec {
            repo_url: CHIAKI_REPO,
            tag: CHIAKI_TAG,
            commit: CHIAKI_COMMIT,
        };
        ensure_chiaki_source(&paths.src_dir, spec, curl_mode);
        let strictness = if paths.is_managed_cache {
            PatchStrictness::Strict
        } else {
            PatchStrictness::BestEffort
        };
        apply_chiaki_audio_fixes(&paths.src_dir, strictness);
        configure_and_build_chiaki(&paths.src_dir, &paths.build_dir, curl_mode);
        std::fs::write(&paths.stamp_path, &desired_stamp)
            .expect("Failed to write libchiaki cache stamp");
    }

    let sdl2_includes = probe_chiaki_system_libs(curl_mode);
    compile_chiaki_bridge(&paths, &sdl2_includes);
    emit_chiaki_link_flags(&paths.build_dir, curl_mode);
}

#[cfg(feature = "ps5-remote-play")]
fn emit_chiaki_rerun_directives() {
    println!("cargo:rerun-if-changed=src/ps5/chiaki_bridge.c");
    println!("cargo:rerun-if-changed=src/ps5/chiaki_bridge.h");
    println!("cargo:rerun-if-env-changed=CHIAKI_NG_SRC_DIR");
}

#[cfg(feature = "ps5-remote-play")]
fn resolve_chiaki_paths() -> ChiakiPaths {
    let manifest_dir =
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR not set"));
    let cache_root = manifest_dir.join("target").join("chiaki-ng-cache");
    let default_src = cache_root.join("src");
    let src_dir = std::env::var("CHIAKI_NG_SRC_DIR")
        .ok()
        .filter(|custom| !custom.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| default_src.clone());
    let build_dir = cache_root.join("build");
    let is_managed_cache = src_dir == default_src;
    ChiakiPaths {
        src_dir,
        stamp_path: build_dir.join(".chiaki_commit_stamp"),
        libchiaki_a: build_dir.join("lib").join("libchiaki.a"),
        build_dir,
        is_managed_cache,
    }
}

#[cfg(feature = "ps5-remote-play")]
fn detect_curl_mode() -> CurlMode {
    let has_wss = Command::new("curl-config")
        .arg("--protocols")
        .output()
        .ok()
        .is_some_and(|o| {
            o.status.success()
                && String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .any(|line| line.trim().eq_ignore_ascii_case("WSS"))
        });
    if has_wss {
        CurlMode::SystemWss
    } else {
        CurlMode::BundledSubmodule
    }
}

#[cfg(feature = "ps5-remote-play")]
fn is_chiaki_cache_fresh(paths: &ChiakiPaths, desired_stamp: &str) -> bool {
    paths.libchiaki_a.is_file()
        && std::fs::read_to_string(&paths.stamp_path)
            .is_ok_and(|stamp| stamp.trim() == desired_stamp)
}

#[cfg(feature = "ps5-remote-play")]
fn probe_chiaki_system_libs(curl_mode: CurlMode) -> Vec<PathBuf> {
    let sdl2 = pkg_config::Config::new()
        .probe("sdl2")
        .expect("Failed to find sdl2 via pkg-config (required for ps5-remote-play feature)");
    let required = ["opus", "openssl", "libevent", "json-c", "miniupnpc"];
    required.iter().for_each(|pkg| {
        pkg_config::Config::new().probe(pkg).unwrap_or_else(|e| {
            panic!(
                "Failed to find {pkg} via pkg-config (required for ps5-remote-play feature): {e}"
            )
        });
    });
    if curl_mode.uses_system_curl() {
        pkg_config::Config::new()
            .probe("libcurl")
            .expect("Failed to find libcurl via pkg-config (required for ps5-remote-play feature)");
    }
    sdl2.include_paths
}

#[cfg(feature = "ps5-remote-play")]
fn compile_chiaki_bridge(paths: &ChiakiPaths, sdl2_includes: &[PathBuf]) {
    let mut bridge = cc::Build::new();
    bridge
        .file("src/ps5/chiaki_bridge.c")
        .include("src/ps5")
        .include(paths.src_dir.join("lib").join("include"))
        .include(paths.build_dir.join("lib").join("include"))
        .include(paths.src_dir.join("third-party").join("nanopb"));
    sdl2_includes.iter().for_each(|inc| {
        bridge.include(inc);
    });
    bridge.compile("michadame_ps5_bridge");
}

#[cfg(feature = "ps5-remote-play")]
fn run_checked(cmd: &mut Command, context: &str) {
    let status = cmd
        .status()
        .unwrap_or_else(|e| panic!("Failed to execute {context}: {e}"));
    if !status.success() {
        panic!("{context} exited with status {status}");
    }
}

#[cfg(feature = "ps5-remote-play")]
fn ensure_chiaki_source(src_dir: &Path, spec: ChiakiRepoSpec, curl_mode: CurlMode) {
    clone_chiaki_if_missing(src_dir, spec);
    checkout_chiaki_commit(src_dir, spec.commit);
    update_chiaki_submodules(src_dir, curl_mode);
}

#[cfg(feature = "ps5-remote-play")]
fn clone_chiaki_if_missing(src_dir: &Path, spec: ChiakiRepoSpec) {
    if src_dir.join("CMakeLists.txt").is_file() {
        return;
    }
    if let Some(parent) = src_dir.parent() {
        std::fs::create_dir_all(parent).expect("Failed to create chiaki-ng cache dir");
    }
    let mut clone = Command::new("git");
    clone
        .args(["clone", "--depth", "1", "--branch", spec.tag, spec.repo_url])
        .arg(src_dir);
    run_checked(&mut clone, "git clone chiaki-ng");
}

#[cfg(feature = "ps5-remote-play")]
fn checkout_chiaki_commit(src_dir: &Path, commit: &str) {
    let current_head = Command::new("git")
        .arg("-C")
        .arg(src_dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    if current_head == commit {
        return;
    }
    let mut fetch = Command::new("git");
    fetch
        .arg("-C")
        .arg(src_dir)
        .args(["fetch", "--depth", "1", "origin", commit]);
    run_checked(&mut fetch, "git fetch pinned chiaki-ng commit");

    let mut checkout = Command::new("git");
    checkout
        .arg("-C")
        .arg(src_dir)
        .args(["checkout", "--detach", commit]);
    run_checked(&mut checkout, "git checkout pinned chiaki-ng commit");
}

#[cfg(feature = "ps5-remote-play")]
fn update_chiaki_submodules(src_dir: &Path, curl_mode: CurlMode) {
    let mut submodules = vec![
        "third-party/gf-complete",
        "third-party/jerasure",
        "third-party/nanopb",
    ];
    if !curl_mode.uses_system_curl() {
        submodules.push("third-party/curl");
    }
    let mut sub_cmd = Command::new("git");
    sub_cmd
        .arg("-C")
        .arg(src_dir)
        .args(["submodule", "update", "--init", "--depth", "1"])
        .args(submodules);
    run_checked(&mut sub_cmd, "git submodule update for libchiaki");
}

#[cfg(feature = "ps5-remote-play")]
fn apply_chiaki_audio_fixes(src_dir: &Path, strictness: PatchStrictness) {
    patch_source_file(
        &src_dir.join("lib/src/audioreceiver.c"),
        &audio_receiver_patches(),
        strictness,
    );
    patch_source_file(
        &src_dir.join("lib/src/takion.c"),
        &takion_patches(),
        strictness,
    );
}

#[cfg(feature = "ps5-remote-play")]
fn apply_single_patch(
    content: String,
    patch: &SourcePatch,
    path: &Path,
    strictness: PatchStrictness,
) -> (String, bool) {
    if content.contains(patch.marker) {
        return (content, false);
    }
    if content.contains(patch.old) {
        return (content.replace(patch.old, patch.new), true);
    }
    if matches!(strictness, PatchStrictness::Strict) {
        panic!(
            "Expected upstream snippet not found while patching {} (marker: {})",
            path.display(),
            patch.marker
        );
    }
    (content, false)
}

#[cfg(feature = "ps5-remote-play")]
fn patch_source_file(full_path: &Path, patches: &[SourcePatch], strictness: PatchStrictness) {
    let initial = std::fs::read_to_string(full_path)
        .unwrap_or_else(|e| panic!("Failed to read {}: {e}", full_path.display()));
    let (updated, changed) =
        patches
            .iter()
            .fold((initial, false), |(content, any_changed), patch| {
                let (next, did_change) = apply_single_patch(content, patch, full_path, strictness);
                (next, any_changed || did_change)
            });
    if changed {
        std::fs::write(full_path, updated)
            .unwrap_or_else(|e| panic!("Failed to write {}: {e}", full_path.display()));
    }
}

#[cfg(feature = "ps5-remote-play")]
fn audio_receiver_patches() -> Vec<SourcePatch> {
    vec![
        audio_prefill_patch(),
        audio_fec_first_patch(),
        audio_plc_lookahead_patch(),
    ]
}

#[cfg(feature = "ps5-remote-play")]
fn audio_prefill_patch() -> SourcePatch {
    SourcePatch {
        marker: "MICHADAME_PATCH_AUDIO_PREFILL",
        old: "#define CHIAKI_AUDIO_JITTER_PREFILL 3\n",
        new: concat!(
            "/* MICHADAME_PATCH_AUDIO_PREFILL: 20 ms lookahead cuts burst stall while preserving 2-frame FEC/reorder */\n",
            "#define CHIAKI_AUDIO_JITTER_PREFILL 2\n",
        ),
    }
}

#[cfg(feature = "ps5-remote-play")]
fn audio_fec_first_patch() -> SourcePatch {
    SourcePatch {
        marker: "MICHADAME_PATCH_AUDIO_FEC_FIRST",
        old: concat!(
            "\tfor(size_t i = 0; i < source_units_count + fec_units_count; i++)\n",
            "\t{\n",
            "\t\tChiakiSeqNum16 frame_index;\n",
            "\t\tif(i < source_units_count)\n",
            "\t\t\tframe_index = packet->frame_index + i;\n",
            "\t\telse\n",
            "\t\t{\n",
            "\t\t\tsize_t fec_index = i - source_units_count;\n",
            "\t\t\tif(audio_receiver->frame_index_startup && packet->frame_index + fec_index < fec_units_count + 1)\n",
            "\t\t\t\tcontinue;\n",
            "\t\t\tframe_index = packet->frame_index - fec_units_count + fec_index;\n",
            "\t\t}\n",
            "\n",
            "\t\tchiaki_audio_receiver_frame(audio_receiver, frame_index, packet->is_haptics, packet->data + unit_size * i, unit_size);\n",
            "\t}\n",
        ),
        new: concat!(
            "\t/* MICHADAME_PATCH_AUDIO_FEC_FIRST: feed older FEC units before current source units */\n",
            "\tfor(size_t fec_index = 0; fec_index < fec_units_count; fec_index++)\n",
            "\t{\n",
            "\t\tif(audio_receiver->frame_index_startup && packet->frame_index + fec_index < fec_units_count + 1)\n",
            "\t\t\tcontinue;\n",
            "\t\tChiakiSeqNum16 frame_index = packet->frame_index - fec_units_count + fec_index;\n",
            "\t\tsize_t unit_offset = source_units_count + fec_index;\n",
            "\t\tchiaki_audio_receiver_frame(audio_receiver, frame_index, packet->is_haptics, packet->data + unit_size * unit_offset, unit_size);\n",
            "\t}\n",
            "\tfor(size_t i = 0; i < source_units_count; i++)\n",
            "\t{\n",
            "\t\tChiakiSeqNum16 frame_index = packet->frame_index + i;\n",
            "\t\tchiaki_audio_receiver_frame(audio_receiver, frame_index, packet->is_haptics, packet->data + unit_size * i, unit_size);\n",
            "\t}\n",
        ),
    }
}

#[cfg(feature = "ps5-remote-play")]
fn audio_plc_lookahead_patch() -> SourcePatch {
    SourcePatch {
        marker: "MICHADAME_PATCH_AUDIO_PLC_LOOKAHEAD",
        old: concat!(
            "\t\t\t\tif(newer_audio_buffered && newest >= 0)\n",
            "\t\t\t\t{\n",
            "\t\t\t\t\tif(audio_receiver->jitter_buffer_count >= CHIAKI_AUDIO_JITTER_PREFILL)\n",
            "\t\t\t\t\t{\n",
            "\t\t\t\t\t\tChiakiSeqNum16 required_lookahead = audio_receiver->next_frame_index + CHIAKI_AUDIO_JITTER_PREFILL;\n",
            "\t\t\t\t\t\tcan_conceal_loss = chiaki_seq_num_16_gt(audio_receiver->jitter_buffer[newest].frame_index, required_lookahead - 1);\n",
            "\t\t\t\t\t}\n",
            "\t\t\t\t\telse\n",
            "\t\t\t\t\t{\n",
            "\t\t\t\t\t\tcan_conceal_loss = true;\n",
            "\t\t\t\t\t}\n",
            "\t\t\t\t}\n",
        ),
        new: concat!(
            "\t\t\t\t/* MICHADAME_PATCH_AUDIO_PLC_LOOKAHEAD: wait for lookahead before Opus PLC */\n",
            "\t\t\t\tif(newer_audio_buffered && newest >= 0)\n",
            "\t\t\t\t{\n",
            "\t\t\t\t\tChiakiSeqNum16 required_lookahead = audio_receiver->next_frame_index + CHIAKI_AUDIO_JITTER_PREFILL;\n",
            "\t\t\t\t\tcan_conceal_loss = audio_receiver->jitter_buffer_count >= CHIAKI_AUDIO_JITTER_BUFFER_SIZE\n",
            "\t\t\t\t\t\t|| chiaki_seq_num_16_gt(audio_receiver->jitter_buffer[newest].frame_index, required_lookahead - 1);\n",
            "\t\t\t\t}\n",
        ),
    }
}

#[cfg(feature = "ps5-remote-play")]
fn takion_patches() -> Vec<SourcePatch> {
    vec![SourcePatch {
        marker: "MICHADAME_PATCH_TAKION_RCVBUF",
        old: concat!(
            "\t\tconst int rcvbuf_val = takion->a_rwnd;\n",
            "\t\tint r = setsockopt(takion->sock, SOL_SOCKET, SO_RCVBUF, (const CHIAKI_SOCKET_BUF_TYPE)&rcvbuf_val, sizeof(rcvbuf_val));\n",
        ),
        new: concat!(
            "\t\t/* MICHADAME_PATCH_TAKION_RCVBUF: avoid shrinking OS UDP receive queue to 100 KiB */\n",
            "\t\tconst int rcvbuf_large = 2 * 1024 * 1024;\n",
            "\t\tint r = setsockopt(takion->sock, SOL_SOCKET, SO_RCVBUF, (const CHIAKI_SOCKET_BUF_TYPE)&rcvbuf_large, sizeof(rcvbuf_large));\n",
            "\t\tif(r < 0)\n",
            "\t\t{\n",
            "\t\t\tconst int rcvbuf_val = takion->a_rwnd;\n",
            "\t\t\tr = setsockopt(takion->sock, SOL_SOCKET, SO_RCVBUF, (const CHIAKI_SOCKET_BUF_TYPE)&rcvbuf_val, sizeof(rcvbuf_val));\n",
            "\t\t}\n",
        ),
    }]
}

#[cfg(feature = "ps5-remote-play")]
fn chiaki_cmake_args(curl_mode: CurlMode) -> Vec<&'static str> {
    vec![
        "-DCMAKE_BUILD_TYPE=Release",
        "-DCMAKE_POSITION_INDEPENDENT_CODE=ON",
        "-DCHIAKI_ENABLE_GUI=OFF",
        "-DCHIAKI_ENABLE_CLI=OFF",
        "-DCHIAKI_ENABLE_TESTS=OFF",
        "-DCHIAKI_ENABLE_ANDROID=OFF",
        "-DCHIAKI_ENABLE_BOREALIS=OFF",
        "-DCHIAKI_ENABLE_SETSU=OFF",
        "-DCHIAKI_ENABLE_STEAMDECK_NATIVE=OFF",
        "-DCHIAKI_ENABLE_STEAM_SHORTCUT=OFF",
        "-DCHIAKI_ENABLE_FFMPEG_DECODER=OFF",
        "-DCHIAKI_ENABLE_PI_DECODER=OFF",
        "-DCHIAKI_ENABLE_SPEEX=OFF",
        "-DCHIAKI_LIB_ENABLE_OPUS=ON",
        "-DCHIAKI_ENABLE_RUDP=ON",
        curl_mode.cmake_flag(),
    ]
}

#[cfg(feature = "ps5-remote-play")]
fn configure_and_build_chiaki(src_dir: &Path, build_dir: &Path, curl_mode: CurlMode) {
    std::fs::create_dir_all(build_dir).expect("Failed to create libchiaki build dir");
    let has_ninja = Command::new("ninja")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());

    let mut cfg = Command::new("cmake");
    cfg.arg("-S").arg(src_dir).arg("-B").arg(build_dir);
    if has_ninja {
        cfg.args(["-G", "Ninja"]);
    }
    cfg.args(chiaki_cmake_args(curl_mode));
    run_checked(&mut cfg, "cmake configure chiaki-lib");

    let jobs = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let mut build = Command::new("cmake");
    build
        .arg("--build")
        .arg(build_dir)
        .args(["--target", "chiaki-lib", "-j", &jobs.to_string()]);
    run_checked(&mut build, "cmake build chiaki-lib");
}

#[cfg(feature = "ps5-remote-play")]
fn emit_chiaki_link_flags(build_dir: &Path, curl_mode: CurlMode) {
    emit_chiaki_search_dirs(build_dir, curl_mode);
    emit_chiaki_static_libs(curl_mode);
    emit_chiaki_shared_libs(curl_mode);
}

#[cfg(feature = "ps5-remote-play")]
fn emit_chiaki_search_dirs(build_dir: &Path, curl_mode: CurlMode) {
    let mut dirs = vec![
        build_dir.join("lib"),
        build_dir.join("third-party"),
        build_dir.join("third-party").join("nanopb"),
    ];
    if !curl_mode.uses_system_curl() {
        dirs.push(build_dir.join("third-party").join("curl").join("lib"));
    }
    dirs.iter()
        .for_each(|dir| println!("cargo:rustc-link-search=native={}", dir.display()));
}

#[cfg(feature = "ps5-remote-play")]
fn emit_chiaki_static_libs(curl_mode: CurlMode) {
    let mut libs = vec!["chiaki", "jerasure", "gf_complete", "protobuf-nanopb"];
    if !curl_mode.uses_system_curl() {
        libs.push("curl");
    }
    libs.iter()
        .for_each(|lib| println!("cargo:rustc-link-lib=static={lib}"));
}

#[cfg(feature = "ps5-remote-play")]
fn emit_chiaki_shared_libs(curl_mode: CurlMode) {
    let mut libs = vec![
        "SDL2",
        "opus",
        "ssl",
        "crypto",
        "event",
        "json-c",
        "miniupnpc",
        "m",
        "pthread",
    ];
    if curl_mode.uses_system_curl() {
        libs.insert(4, "curl");
    }
    libs.iter()
        .for_each(|lib| println!("cargo:rustc-link-lib={lib}"));
}
