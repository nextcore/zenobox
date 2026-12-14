use axum::{
    body::{Body, Bytes},
    extract::Query,
    http::{header, StatusCode},
    response::Response,
    Json,
};
use futures_util::stream;
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;

#[derive(Debug, Deserialize)]
pub struct BuildQuery {
    pub t: Option<String>,
    pub dockerfile: Option<String>,
    pub q: Option<bool>,
    pub buildargs: Option<String>,
}

/// Unpack a tar or gzip-compressed tar build context into `dest`.
fn unpack_build_context(body: &[u8], dest: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dest).map_err(|e| format!("Failed to create build dir: {}", e))?;
    // Detect gzip magic bytes (0x1f, 0x8b)
    if body.len() >= 2 && body[0] == 0x1f && body[1] == 0x8b {
        let gz = flate2::read::GzDecoder::new(Cursor::new(body));
        let mut archive = tar::Archive::new(gz);
        archive
            .unpack(dest)
            .map_err(|e| format!("Failed to unpack tar.gz context: {}", e))?;
    } else {
        let mut archive = tar::Archive::new(Cursor::new(body));
        archive
            .unpack(dest)
            .map_err(|e| format!("Failed to unpack tar context: {}", e))?;
    }
    Ok(())
}

/// Parse Dockerfile into a list of (INSTRUCTION, ARGS) pairs, handling line continuations (`\`).
fn parse_dockerfile(content: &str) -> Vec<(String, String)> {
    let mut instructions = Vec::new();
    let mut current = String::new();

    for raw_line in content.lines() {
        let trimmed = raw_line.trim();
        if current.is_empty() && (trimmed.is_empty() || trimmed.starts_with('#')) {
            continue;
        }
        if let Some(stripped) = trimmed.strip_suffix('\\') {
            current.push_str(stripped);
            current.push(' ');
        } else {
            current.push_str(trimmed);
            let full = current.trim().to_string();
            current.clear();
            if !full.is_empty() && !full.starts_with('#') {
                if let Some((cmd, rest)) = full.split_once(char::is_whitespace) {
                    instructions.push((cmd.to_uppercase(), rest.trim().to_string()));
                } else {
                    instructions.push((full.to_uppercase(), String::new()));
                }
            }
        }
    }
    instructions
}

fn ndjson_stream_line(msg: &str) -> Bytes {
    let line = format!("{}\n", json!({ "stream": msg }));
    Bytes::from(line)
}

fn ndjson_error_line(msg: &str) -> Bytes {
    let line = format!(
        "{}\n",
        json!({
            "errorDetail": { "message": msg },
            "error": msg
        })
    );
    Bytes::from(line)
}

/// Substitute `${VAR}` and `$VAR` in `input` using `vars`.
fn substitute_args(input: &str, vars: &HashMap<String, String>) -> String {
    let mut out = input.to_string();
    for (k, v) in vars {
        out = out.replace(&format!("${{{}}}", k), v);
        out = out.replace(&format!("${}", k), v);
    }
    out
}

/// Handle `POST /build` (classic Docker Engine API Dockerfile build).
pub async fn build_image_docker(Query(query): Query<BuildQuery>, body: Bytes) -> Response {
    let tag = query.t.unwrap_or_else(|| "zenobox-build:latest".to_string());
    let dockerfile_rel = query.dockerfile.unwrap_or_else(|| "Dockerfile".to_string());
    let quiet = query.q.unwrap_or(false);
    let build_args: HashMap<String, String> = query
        .buildargs
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();

    let (tx, rx) = mpsc::channel::<Bytes>(64);

    tokio::spawn(async move {
        let build_id = format!("zenobox-build-{}", rand::random::<u32>());
        let ctx_dir = PathBuf::from(format!("/tmp/{}", build_id));

        if let Err(e) = unpack_build_context(&body, &ctx_dir) {
            let _ = tx.send(ndjson_error_line(&e)).await;
            let _ = std::fs::remove_dir_all(&ctx_dir);
            return;
        }

        let df_path = ctx_dir.join(&dockerfile_rel);
        let df_content = match std::fs::read_to_string(&df_path) {
            Ok(c) => c,
            Err(e) => {
                let _ = tx
                    .send(ndjson_error_line(&format!(
                        "Cannot locate specified Dockerfile: {} ({})",
                        dockerfile_rel, e
                    )))
                    .await;
                let _ = std::fs::remove_dir_all(&ctx_dir);
                return;
            }
        };

        let steps = parse_dockerfile(&df_content);
        if steps.is_empty() {
            let _ = tx
                .send(ndjson_error_line("Dockerfile has no instructions"))
                .await;
            let _ = std::fs::remove_dir_all(&ctx_dir);
            return;
        }

        let total = steps.len();
        let data_dir = crate::utils::DEFAULT_DATA_DIR;
        let mut base_layers: Vec<String> = Vec::new();
        let mut mounted = false;
        let mut workdir = String::from("/");
        let mut env_vars: Vec<String> = Vec::new();
        let mut cmd_val: Option<Vec<String>> = None;
        let mut entrypoint_val: Option<Vec<String>> = None;
        let mut user_val: Option<String> = None;
        let mut exposed_ports: HashMap<String, serde_json::Value> = HashMap::new();
        let mut labels: HashMap<String, String> = HashMap::new();
        let mut volumes: HashMap<String, serde_json::Value> = HashMap::new();
        let mut active_args = build_args.clone();
        let mut stage_roots: HashMap<String, PathBuf> = HashMap::new();
        let mut current_stage_name: Option<String> = None;

        for (idx, (cmd, raw_args)) in steps.iter().enumerate() {
            let args = substitute_args(raw_args, &active_args);
            if !quiet {
                let _ = tx
                    .send(ndjson_stream_line(&format!(
                        "Step {}/{} : {} {}\n",
                        idx + 1,
                        total,
                        cmd,
                        args
                    )))
                    .await;
            }

            match cmd.as_str() {
                "ARG" => {
                    if let Some((k, v)) = args.split_once('=') {
                        let key = k.trim().to_string();
                        active_args
                            .entry(key)
                            .or_insert_with(|| v.trim().trim_matches('"').to_string());
                    } else {
                        let key = args.trim().to_string();
                        active_args.entry(key).or_default();
                    }
                }
                "FROM" => {
                    // Save previous stage rootfs if multi-stage
                    if let Some(prev_stage) = current_stage_name.take() {
                        stage_roots.insert(prev_stage, crate::utils::rootfs_dir(data_dir, &build_id));
                    }
                    let tokens: Vec<&str> = args.split_whitespace().collect();
                    let base_image = tokens.first().copied().unwrap_or("alpine:latest");
                    if let Some(as_pos) = tokens.iter().position(|t| t.eq_ignore_ascii_case("AS")) {
                        if let Some(stage) = tokens.get(as_pos + 1) {
                            current_stage_name = Some((*stage).to_string());
                        }
                    }
                    if base_image != "scratch" {
                        match crate::image::pull_image_with_progress(base_image, None).await {
                            Ok(layers) => base_layers = layers,
                            Err(e) => {
                                let _ = tx
                                    .send(ndjson_error_line(&format!(
                                        "Failed to pull base image {}: {}",
                                        base_image, e
                                    )))
                                    .await;
                                let _ = std::fs::remove_dir_all(&ctx_dir);
                                return;
                            }
                        }
                        if let Err(e) = crate::image::mount_overlayfs(base_image, data_dir, &build_id) {
                            let _ = tx
                                .send(ndjson_error_line(&format!(
                                    "Failed to mount overlayfs for {}: {}",
                                    base_image, e
                                )))
                                .await;
                            let _ = std::fs::remove_dir_all(&ctx_dir);
                            return;
                        }
                        mounted = true;
                    } else {
                        let rootfs = crate::utils::rootfs_dir(data_dir, &build_id);
                        let diff = crate::utils::container_dir(data_dir, &build_id).join("diff");
                        let _ = std::fs::create_dir_all(&rootfs);
                        let _ = std::fs::create_dir_all(&diff);
                    }
                }
                "WORKDIR" => {
                    workdir = if args.starts_with('/') {
                        args.clone()
                    } else {
                        format!("{}/{}", workdir.trim_end_matches('/'), args)
                    };
                    let target_dir = crate::utils::rootfs_dir(data_dir, &build_id)
                        .join(workdir.trim_start_matches('/'));
                    let _ = std::fs::create_dir_all(&target_dir);
                }
                "ENV" => {
                    if let Some((k, v)) = args.split_once('=') {
                        env_vars.push(format!("{}={}", k.trim(), v.trim().trim_matches('"')));
                    } else if let Some((k, v)) = args.split_once(char::is_whitespace) {
                        env_vars.push(format!("{}={}", k.trim(), v.trim().trim_matches('"')));
                    }
                }
                "COPY" | "ADD" => {
                    let parts: Vec<&str> = args.split_whitespace().collect();
                    let mut from_stage: Option<&str> = None;
                    let mut path_parts: Vec<&str> = Vec::new();
                    for p in &parts {
                        if let Some(stage) = p.strip_prefix("--from=") {
                            from_stage = Some(stage);
                        } else if !p.starts_with("--") {
                            path_parts.push(p);
                        }
                    }
                    if path_parts.len() >= 2 {
                        let src_rel = path_parts[0].trim_start_matches('/');
                        let dst_rel = path_parts[path_parts.len() - 1];
                        let src_base = from_stage
                            .and_then(|s| stage_roots.get(s))
                            .unwrap_or(&ctx_dir);
                        let src_path = src_base.join(src_rel);
                        let rootfs = crate::utils::rootfs_dir(data_dir, &build_id);
                        let dst_path = if dst_rel.starts_with('/') {
                            rootfs.join(dst_rel.trim_start_matches('/'))
                        } else {
                            rootfs.join(workdir.trim_start_matches('/')).join(dst_rel)
                        };
                        if let Some(parent) = dst_path.parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        if src_path.is_dir() {
                            let _ = crate::utils::run_privileged_output(
                                "cp",
                                &["-a", &src_path.to_string_lossy(), &dst_path.to_string_lossy()],
                            );
                        } else if src_path.exists() {
                            let _ = std::fs::copy(&src_path, &dst_path);
                        }
                    }
                }
                "RUN" => {
                    let rootfs = crate::utils::rootfs_dir(data_dir, &build_id);
                    let shell_cmd = format!("cd {} && {}", workdir, args);
                    let output = crate::utils::run_privileged_output(
                        "chroot",
                        &[&rootfs.to_string_lossy(), "/bin/sh", "-c", &shell_cmd],
                    );
                    match output {
                        Ok(out) => {
                            let stdout = String::from_utf8_lossy(&out.stdout);
                            if !stdout.is_empty() && !quiet {
                                let _ = tx.send(ndjson_stream_line(&stdout)).await;
                            }
                            if !out.status.success() {
                                let stderr = String::from_utf8_lossy(&out.stderr);
                                let _ = tx
                                    .send(ndjson_error_line(&format!(
                                        "RUN failed: {}",
                                        stderr.trim()
                                    )))
                                    .await;
                                if mounted {
                                    let _ = crate::utils::run_privileged_output(
                                        "umount",
                                        &[&rootfs.to_string_lossy()],
                                    );
                                }
                                let _ = std::fs::remove_dir_all(&ctx_dir);
                                return;
                            }
                        }
                        Err(e) => {
                            let _ = tx
                                .send(ndjson_error_line(&format!("Failed to execute RUN: {}", e)))
                                .await;
                            let _ = std::fs::remove_dir_all(&ctx_dir);
                            return;
                        }
                    }
                }
                "CMD" => {
                    if let Ok(parsed) = serde_json::from_str::<Vec<String>>(&args) {
                        cmd_val = Some(parsed);
                    } else {
                        cmd_val = Some(vec!["/bin/sh".into(), "-c".into(), args.clone()]);
                    }
                }
                "ENTRYPOINT" => {
                    if let Ok(parsed) = serde_json::from_str::<Vec<String>>(&args) {
                        entrypoint_val = Some(parsed);
                    } else {
                        entrypoint_val = Some(vec!["/bin/sh".into(), "-c".into(), args.clone()]);
                    }
                }
                "USER" => {
                    user_val = Some(args.trim().to_string());
                }
                "EXPOSE" => {
                    for port in args.split_whitespace() {
                        let key = if port.contains('/') {
                            port.to_string()
                        } else {
                            format!("{}/tcp", port)
                        };
                        exposed_ports.insert(key, json!({}));
                    }
                }
                "LABEL" => {
                    if let Some((k, v)) = args.split_once('=') {
                        labels.insert(
                            k.trim().to_string(),
                            v.trim().trim_matches('"').to_string(),
                        );
                    }
                }
                "VOLUME" => {
                    if let Ok(parsed) = serde_json::from_str::<Vec<String>>(&args) {
                        for v in parsed {
                            volumes.insert(v, json!({}));
                        }
                    } else {
                        for v in args.split_whitespace() {
                            volumes.insert(v.to_string(), json!({}));
                        }
                    }
                }
                _ => {}
            }
        }

        // Unmount overlayfs and commit the diff layer into zenobox's image store
        let rootfs = crate::utils::rootfs_dir(data_dir, &build_id);
        if mounted {
            let _ = crate::utils::run_privileged_output("umount", &[&rootfs.to_string_lossy()]);
        }

        let new_layer_id = format!("sha256:{:032x}", rand::random::<u128>());
        let diff_dir = crate::utils::container_dir(data_dir, &build_id).join("diff");
        let layer_rootfs = PathBuf::from(data_dir)
            .join("images")
            .join("layers")
            .join(&new_layer_id)
            .join("rootfs");
        if diff_dir.exists() {
            if let Some(parent) = layer_rootfs.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if std::fs::rename(&diff_dir, &layer_rootfs).is_ok() {
                base_layers.push(new_layer_id.clone());
            }
        }

        // Save image metadata (layers.json & config.json)
        let (repo, img_tag) = tag.split_once(':').unwrap_or((&tag, "latest"));
        let cache_dir_name = format!("{}_{}", repo, img_tag)
            .replace('/', "_")
            .replace(':', "_");
        let image_cache_dir = PathBuf::from(data_dir).join("images").join(&cache_dir_name);
        let _ = std::fs::create_dir_all(&image_cache_dir);
        if let Ok(layers_json) = serde_json::to_string_pretty(&base_layers) {
            let _ = std::fs::write(image_cache_dir.join("layers.json"), layers_json);
        }
        let config_json = json!({
            "config": {
                "WorkingDir": workdir,
                "Env": env_vars,
                "Cmd": cmd_val,
                "Entrypoint": entrypoint_val,
                "User": user_val,
                "ExposedPorts": exposed_ports,
                "Labels": labels,
                "Volumes": volumes,
            }
        });
        let _ = std::fs::write(
            image_cache_dir.join("config.json"),
            serde_json::to_string_pretty(&config_json).unwrap_or_default(),
        );

        let _ = std::fs::remove_dir_all(crate::utils::container_dir(data_dir, &build_id));

        let fake_id = format!("sha256:{:064x}", rand::random::<u128>());
        let _ = tx
            .send(Bytes::from(format!(
                "{}\n",
                json!({ "aux": { "ID": fake_id } })
            )))
            .await;
        if !quiet {
            let _ = tx
                .send(ndjson_stream_line(&format!("Successfully tagged {}\n", tag)))
                .await;
        }

        let _ = std::fs::remove_dir_all(&ctx_dir);
    });

    let stream = stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|chunk| (Ok::<_, std::io::Error>(chunk), rx))
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

/// Stub for BuildKit `/session` and `/grpc` endpoints used by `docker buildx`.
pub async fn buildkit_not_supported() -> (StatusCode, Json<serde_json::Value>) {
    (
        StatusCode::NOT_IMPLEMENTED,
        Json(json!({
            "message": "BuildKit gRPC (/session, /grpc) is not yet supported in zenobox; use classic /build (DOCKER_BUILDKIT=0)"
        })),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_dockerfile_and_continuations() {
        let df = r#"
# Comment
FROM alpine:3.19 AS builder
ARG VERSION=1.0
RUN apk add --no-cache \
    curl \
    git
WORKDIR /app
COPY --from=builder /out /app/out
CMD ["./app"]
"#;
        let steps = parse_dockerfile(df);
        assert_eq!(steps.len(), 6);
        assert_eq!(steps[0], ("FROM".into(), "alpine:3.19 AS builder".into()));
        assert_eq!(steps[1], ("ARG".into(), "VERSION=1.0".into()));
        assert_eq!(steps[2].0, "RUN");
        assert!(steps[2].1.contains("curl") && steps[2].1.contains("git"));
        assert_eq!(steps[3], ("WORKDIR".into(), "/app".into()));
        assert_eq!(steps[4], ("COPY".into(), "--from=builder /out /app/out".into()));
        assert_eq!(steps[5], ("CMD".into(), "[\"./app\"]".into()));
    }

    #[test]
    fn test_substitute_args() {
        let mut vars = HashMap::new();
        vars.insert("APP".into(), "zenobox".into());
        vars.insert("VER".into(), "0.2.13".into());
        assert_eq!(
            substitute_args("echo $APP-${VER}", &vars),
            "echo zenobox-0.2.13"
        );
    }
}
