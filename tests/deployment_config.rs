use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn repository_file(name: &str) -> String {
    fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(name))
        .expect("repository file should be readable")
}

#[test]
fn runtime_image_installs_the_healthcheck_executable() {
    let dockerfile = repository_file("Dockerfile");
    let runtime_stage = dockerfile
        .split("FROM debian:trixie-slim AS runtime")
        .nth(1)
        .expect("runtime stage should be present");
    let runtime_packages = runtime_stage
        .split("# Create a non-root user")
        .next()
        .expect("runtime package installation should precede user creation");

    assert!(
        runtime_packages
            .split_whitespace()
            .any(|word| word.trim_end_matches('\\') == "curl"),
        "the healthcheck invokes curl, but the runtime image does not install it"
    );
}

#[test]
fn compose_config_succeeds_without_dotenv() {
    if !docker_compose_available() {
        eprintln!("Skipping: Docker Compose is not available in this environment");
        return;
    }

    let temp_dir =
        std::env::temp_dir().join(format!("mark-7-g-compose-test-{}", std::process::id()));
    fs::create_dir_all(&temp_dir).expect("temporary directory should be creatable");
    fs::copy(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("docker-compose.yml"),
        temp_dir.join("docker-compose.yml"),
    )
    .expect("compose file should be copyable");

    let output = Command::new("docker")
        .args(["compose", "--project-directory"])
        .arg(&temp_dir)
        .args(["-f"])
        .arg(temp_dir.join("docker-compose.yml"))
        .args(["config", "--quiet"])
        .output()
        .expect("Docker Compose should be available");

    let _ = fs::remove_dir_all(&temp_dir);

    assert!(
        output.status.success(),
        "fresh-checkout compose config failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn docker_compose_available() -> bool {
    Command::new("docker")
        .args(["compose", "version"])
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}
