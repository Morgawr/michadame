use std::path::{Path, PathBuf};
use std::process::Command;

const EXPECTED_MIN_SHADERS: usize = 58;
const EXPECTED_MIN_VTUBER_SHADERS: usize = 4;

fn shaders_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join("video")
        .join("shaders")
}

fn vtuber_shaders_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join("vtuber")
        .join("vrm")
        .join("shaders")
}

fn ensure_validator_available(validator_bin: &str) -> Result<(), String> {
    match Command::new(validator_bin).arg("--version").output() {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            Err(format!(
                "glslangValidator ('{validator_bin}') is required for shader validation, \
                 but '--version' exited with status {}: {stdout} {stderr}",
                output.status
            ))
        }
        Err(err) => Err(format!(
            "glslangValidator ('{validator_bin}') is required for shader validation, \
             but failed to launch: {err}"
        )),
    }
}

fn sorted_dir_paths(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let entries = std::fs::read_dir(dir).map_err(|err| {
        format!(
            "Failed to read shaders directory '{}': {err}",
            dir.display()
        )
    })?;
    let mut paths: Vec<PathBuf> = entries
        .map(|entry| {
            entry.map(|e| e.path()).map_err(|err| {
                format!(
                    "Failed to read directory entry in '{}': {err}",
                    dir.display()
                )
            })
        })
        .collect::<Result<_, _>>()?;
    paths.sort();
    Ok(paths)
}

fn shader_stage_for_name(file_name: &str) -> Option<&'static str> {
    if file_name.starts_with("cs_") {
        Some("comp")
    } else if file_name.starts_with("fs_") {
        Some("frag")
    } else if file_name.starts_with("vs_") {
        Some("vert")
    } else {
        None
    }
}

fn validate_single_shader(path: &Path, validator_bin: &str) -> Result<(), String> {
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("<invalid-utf8>");
    if !path.is_file() || path.extension().and_then(|s| s.to_str()) != Some("glsl") {
        return Err(format!(
            "Unexpected non-.glsl file in shaders directory: {file_name}"
        ));
    }
    let stage = shader_stage_for_name(file_name).ok_or_else(|| {
        format!("Unknown shader stage for file {file_name} (expected cs_, fs_, or vs_ prefix)")
    })?;
    let output = Command::new(validator_bin)
        .args(["-S", stage])
        .arg(path)
        .output()
        .map_err(|err| format!("Failed to execute {validator_bin} for {file_name}: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(format!(
            "Shader {file_name} failed to compile:\n{stdout}\n{stderr}"
        ));
    }
    Ok(())
}

fn validate_shaders_in_dir(shaders_dir: &Path, validator_bin: &str) -> Result<usize, String> {
    ensure_validator_available(validator_bin)?;
    let paths = sorted_dir_paths(shaders_dir)?;
    let mut validated = 0usize;
    let failed: Vec<String> = paths
        .iter()
        .filter_map(|path| match validate_single_shader(path, validator_bin) {
            Ok(()) => {
                validated += 1;
                None
            }
            Err(err) => Some(err),
        })
        .collect();
    if !failed.is_empty() {
        return Err(format!(
            "{} shaders failed validation:\n\n{}",
            failed.len(),
            failed.join("\n\n")
        ));
    }
    if validated == 0 {
        return Err(format!(
            "No .glsl shaders were found in '{}'",
            shaders_dir.display()
        ));
    }
    Ok(validated)
}

#[test]
fn test_glsl_shaders_compile() {
    let dir = shaders_dir();
    let total_count =
        validate_shaders_in_dir(&dir, "glslangValidator").expect("Shader validation failed");
    assert!(
        total_count >= EXPECTED_MIN_SHADERS,
        "Expected at least {EXPECTED_MIN_SHADERS} validated shaders, found {total_count}"
    );
    let vtuber_dir = vtuber_shaders_dir();
    let vtuber_count = validate_shaders_in_dir(&vtuber_dir, "glslangValidator")
        .expect("VTuber shader validation failed");
    assert!(
        vtuber_count >= EXPECTED_MIN_VTUBER_SHADERS,
        "Expected at least {EXPECTED_MIN_VTUBER_SHADERS} validated VTuber shaders, found {vtuber_count}"
    );
}

#[test]
fn test_missing_validator_fails() {
    let dir = shaders_dir();
    let result = validate_shaders_in_dir(&dir, "nonexistent_glslang_validator_binary_xyz");
    let err = result.expect_err("Expected missing validator binary to fail shader validation");
    assert!(
        err.contains("glslangValidator"),
        "Unexpected error message: {err}"
    );
}

#[test]
fn test_unknown_shader_stage_fails() {
    let temp = tempfile::tempdir().expect("Failed to create temp shader dir");
    let valid_vs =
        "#version 330 core\nvoid main() {\n    gl_Position = vec4(0.0, 0.0, 0.0, 1.0);\n}\n";
    std::fs::write(temp.path().join("vs_test.glsl"), valid_vs)
        .expect("Failed to write vs_test.glsl");
    std::fs::write(temp.path().join("xx_unknown.glsl"), valid_vs)
        .expect("Failed to write xx_unknown.glsl");

    let result = validate_shaders_in_dir(temp.path(), "glslangValidator");
    let err = result.expect_err("Expected unknown shader stage prefix to fail validation");
    assert!(
        err.contains("xx_unknown.glsl"),
        "Expected error to mention xx_unknown.glsl, got: {err}"
    );
}

#[test]
fn test_empty_shader_dir_fails() {
    let temp = tempfile::tempdir().expect("Failed to create empty temp shader dir");
    let result = validate_shaders_in_dir(temp.path(), "glslangValidator");
    assert!(
        result.is_err(),
        "Expected empty shader directory to fail validation"
    );
}
