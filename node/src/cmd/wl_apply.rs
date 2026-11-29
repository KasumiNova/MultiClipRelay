use std::collections::HashMap;
use std::time::{Duration, Instant};

use tokio::io::AsyncReadExt;

use utils::{Kind, Message};

use node::clipboard::wl_copy_multi;
use node::consts::{APPLIED_MARKER_MIME, FILE_SUPPRESS_KEY, GNOME_COPIED_FILES_MIME, URI_LIST_MIME};
use node::hash::sha256_hex;
use node::history::record_recv;
use node::image_mode::ImageMode;
use node::net::{connect, send_join};
use node::paths::{first_8, is_tar_payload, received_dir, safe_for_filename};
use node::suppress::{set_file_suppress, set_suppress};
use node::transfer_file::{build_uri_list, unpack_tar_bytes};
use node::transfer_image::to_png;

const RECENT_APPLIED_TTL: Duration = Duration::from_secs(3);

struct RecentApplied {
    entries: HashMap<String, (String, Instant)>,
    ttl: Duration,
}

impl RecentApplied {
    fn new(ttl: Duration) -> Self {
        Self {
            entries: HashMap::new(),
            ttl,
        }
    }

    fn is_recent(&self, key: &str, sha: &str) -> bool {
        self.entries
            .get(key)
            .map(|(last_sha, ts)| last_sha == sha && ts.elapsed() < self.ttl)
            .unwrap_or(false)
    }

    fn record(&mut self, key: impl Into<String>, sha: impl Into<String>) {
        self.entries.insert(key.into(), (sha.into(), Instant::now()));
    }
}

fn applied_marker_item(kind: &str, sha: &str) -> (String, Vec<u8>) {
    (
        APPLIED_MARKER_MIME.to_string(),
        format!("applied\nkind={}\nsha={}\n", kind, sha).into_bytes(),
    )
}

fn image_ext_from_mime(mime: &str) -> Option<&'static str> {
    match mime {
        "image/png" => Some("png"),
        "image/jpeg" => Some("jpg"),
        "image/jpg" => Some("jpg"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        _ => None,
    }
}

pub(super) async fn run_wl_apply(
    ctx: &super::Ctx,
    room: &str,
    relay: &str,
    image_mode: ImageMode,
) -> anyhow::Result<()> {
    // Guard against accidentally starting multiple appliers (which can cause confusing race-y clipboard behavior).
    let _lock = super::acquire_instance_lock(&ctx.state_dir, "wl-apply", room, relay)?;

    // Heartbeat + reconnect:
    // - If the TCP connection drops, don't exit cleanly (systemd won't restart on exit 0).
    // - Periodically send Join as a lightweight heartbeat to keep NAT/stateful firewalls happy.
    let reconnect_backoff = Duration::from_millis(800);
    let heartbeat_interval = Duration::from_secs(20);

    // Short-window loop-prevention: skip duplicate deliveries within RECENT_APPLIED_TTL,
    // without permanently blocking future re-copies of the same content.
    let mut recent_applied = RecentApplied::new(RECENT_APPLIED_TTL);

    loop {
        let stream = match connect(relay).await {
            Ok(s) => s,
            Err(e) => {
                log::warn!("wl-apply: connect failed: {e:?}");
                tokio::time::sleep(reconnect_backoff).await;
                continue;
            }
        };

        let (mut reader, mut writer) = stream.into_split();
        if let Err(e) = send_join(&mut writer, &ctx.device_id, &ctx.device_name, room).await {
            log::warn!("wl-apply: send join failed: {e:?}");
            tokio::time::sleep(reconnect_backoff).await;
            continue;
        }
        log::info!("wl-apply: connected room='{}' relay='{}'", room, relay);
        println!("wl-apply: room='{}' relay='{}'", room, relay);

        let mut hb = tokio::time::interval(heartbeat_interval);
        hb.tick().await;

        loop {
            let len: usize = tokio::select! {
                _ = hb.tick() => {
                    if let Err(e) = send_join(&mut writer, &ctx.device_id, &ctx.device_name, room).await {
                        log::warn!("wl-apply: heartbeat failed (will reconnect): {e:?}");
                        break;
                    }
                    continue;
                }
                res = reader.read_u32() => {
                    match res {
                        Ok(l) => l as usize,
                        Err(e) => {
                            log::warn!("wl-apply: read failed (will reconnect): {e:?}");
                            break;
                        }
                    }
                }
            };

            let mut buf = vec![0u8; len];
            if let Err(e) = reader.read_exact(&mut buf).await {
                log::warn!("wl-apply: read payload failed (will reconnect): {e:?}");
                break;
            }
            let msg = match Message::try_from_bytes(&buf) {
                Ok(m) => m,
                Err(e) => {
                    let prefix_len = buf.len().min(16);
                    log::warn!(
                        "wl-apply: decode failed (will reconnect): len={} prefix={:02x?} err={:?}",
                        len,
                        &buf[..prefix_len],
                        e
                    );
                    break;
                }
            };
            log::debug!(
                "wl-apply: recv kind={:?} from={} mime={:?} bytes={} sha={:?}",
                msg.kind,
                msg.device_id,
                msg.mime,
                msg.payload.as_ref().map(|p| p.len()).unwrap_or(0),
                msg.sha256
            );

            // don't apply our own
            if msg.device_id == ctx.device_id {
                continue;
            }
            if let Some(sha) = msg.sha256.as_deref() {
                let key = msg.mime.clone().unwrap_or_else(|| "(no-mime)".to_string());
                if recent_applied.is_recent(&key, sha) {
                    continue;
                }
            }

            match msg.kind {
                Kind::Text => {
                    if let Some(payload) = msg.payload.as_deref() {
                        let sha = msg.sha256.clone().unwrap_or_else(|| sha256_hex(payload));
                        if recent_applied.is_recent("text/plain;charset=utf-8", &sha) {
                            continue;
                        }
                        let preview = String::from_utf8_lossy(payload)
                            .chars()
                            .take(120)
                            .collect::<String>();
                        log::debug!("wl-apply: text preview={}", preview);

                        // Write suppress markers BEFORE touching the clipboard so wl-watch
                        // cannot race ahead of suppression on the instant wl_copy commits.
                        set_suppress(
                            &ctx.state_dir,
                            room,
                            "text/plain;charset=utf-8",
                            &sha,
                            Duration::from_secs(2),
                        )
                        .await;
                        set_suppress(
                            &ctx.state_dir,
                            room,
                            "text/plain",
                            &sha,
                            Duration::from_secs(2),
                        )
                        .await;

                        let items = vec![
                            ("text/plain;charset=utf-8".to_string(), payload.to_vec()),
                            ("text/plain".to_string(), payload.to_vec()),
                            applied_marker_item("text", &sha),
                        ];
                        if let Err(e) = wl_copy_multi(items).await {
                            log::warn!("wl-apply: wl_copy_multi(text) failed: {:#}", e);
                            continue;
                        }
                        record_recv(&ctx.device_id, Some(ctx.device_name.clone()), room, relay, &msg).await;
                        recent_applied.record("text/plain;charset=utf-8", sha);
                        println!("applied text ({} bytes)", payload.len());
                    }
                }
                Kind::Image => {
                    if let Some(payload) = msg.payload.as_deref() {
                        let mime = msg.mime.clone().unwrap_or_else(|| "image/png".to_string());
                        let sha = msg.sha256.clone().unwrap_or_else(|| sha256_hex(payload));
                        if recent_applied.is_recent(&mime, &sha) {
                            continue;
                        }

                        // Best-effort: persist the received image so the UI can preview it.
                        // Path convention: $XDG_DATA_HOME/multicliprelay/received/<sha8>/image.<ext>
                        let sha8 = first_8(&sha).to_string();
                        let dir = received_dir().join(&sha8);
                        tokio::fs::create_dir_all(&dir).await.ok();
                        if let Some(ext) = image_ext_from_mime(&mime) {
                            let p = dir.join(format!("image.{ext}"));
                            if let Err(e) = tokio::fs::write(&p, payload).await {
                                log::debug!("wl-apply: failed to cache image preview {}: {:#}", p.display(), e);
                            }
                        } else {
                            let p = dir.join("image.bin");
                            if let Err(e) = tokio::fs::write(&p, payload).await {
                                log::debug!("wl-apply: failed to cache image preview {}: {:#}", p.display(), e);
                            }
                        }

                        let (mut items, suppress_items, summary): (
                            Vec<(String, Vec<u8>)>,
                            Vec<(String, String)>,
                            String,
                        ) = match image_mode {
                            ImageMode::ForcePng => {
                                let (apply_mime, apply_bytes) = match to_png(payload) {
                                    Ok(png) => ("image/png".to_string(), png),
                                    Err(e) => {
                                        log::warn!("wl-apply: to_png failed, falling back to {}: {:#}", mime, e);
                                        (mime.clone(), payload.to_vec())
                                    }
                                };
                                if apply_mime == "image/png" {
                                    let p = dir.join("image.png");
                                    let _ = tokio::fs::write(&p, &apply_bytes).await;
                                }
                                let apply_sha = sha256_hex(&apply_bytes);
                                let mut sup = vec![(apply_mime.clone(), apply_sha)];
                                if sup[0].1 != sha {
                                    sup.push((apply_mime.clone(), sha.clone()));
                                }
                                let summary = format!("applied {} ({} bytes)", apply_mime, apply_bytes.len());
                                (vec![(apply_mime, apply_bytes)], sup, summary)
                            }
                            ImageMode::Passthrough => {
                                let apply_mime = mime.clone();
                                let apply_bytes = payload.to_vec();
                                let summary = format!("applied {} ({} bytes)", apply_mime, apply_bytes.len());
                                (
                                    vec![(apply_mime.clone(), apply_bytes)],
                                    vec![(apply_mime, sha.clone())],
                                    summary,
                                )
                            }
                            ImageMode::MultiMime => {
                                if mime == "image/png" {
                                    let apply_bytes = payload.to_vec();
                                    let summary = format!("applied image/png ({} bytes)", apply_bytes.len());
                                    (
                                        vec![("image/png".to_string(), apply_bytes)],
                                        vec![("image/png".to_string(), sha.clone())],
                                        summary,
                                    )
                                } else {
                                    let orig_bytes = payload.to_vec();
                                    let mut items = vec![(mime.clone(), orig_bytes.clone())];
                                    let mut sup = vec![(mime.clone(), sha.clone())];
                                    match to_png(&orig_bytes) {
                                        Ok(png) => {
                                            let png_sha = sha256_hex(&png);
                                            items.push(("image/png".to_string(), png));
                                            sup.push(("image/png".to_string(), png_sha));
                                        }
                                        Err(e) => {
                                            log::warn!("wl-apply: multi-mime png fallback failed: {:#}", e);
                                        }
                                    }
                                    let summary = format!("applied multi-mime {} (+png fallback)", mime);
                                    (items, sup, summary)
                                }
                            }
                            ImageMode::SpoofPng => {
                                if mime != "image/png" {
                                    log::warn!(
                                        "spoof-png: offering image/png with original payload mime={}",
                                        mime
                                    );
                                }
                                let apply_bytes = payload.to_vec();
                                let summary = format!(
                                    "applied spoof-png (orig {} bytes as image/png)",
                                    apply_bytes.len()
                                );
                                (
                                    vec![("image/png".to_string(), apply_bytes)],
                                    vec![("image/png".to_string(), sha.clone())],
                                    summary,
                                )
                            }
                        };

                        // Write suppress markers BEFORE touching the clipboard and include
                        // APPLIED_MARKER_MIME so wl-watch short-circuits before reading bytes.
                        for (m, s) in &suppress_items {
                            set_suppress(&ctx.state_dir, room, m, s, Duration::from_secs(2)).await;
                        }
                        items.push(applied_marker_item("image", &sha));

                        if let Err(e) = wl_copy_multi(items).await {
                            log::warn!("wl-apply: wl_copy_multi(image) failed: {:#}", e);
                            continue;
                        }
                        record_recv(&ctx.device_id, Some(ctx.device_name.clone()), room, relay, &msg).await;
                        for (m, s) in suppress_items {
                            recent_applied.record(m, s);
                        }
                        recent_applied.record(mime, sha);
                        println!("{}", summary);
                    }
                }
                Kind::File => {
                    let Some(payload) = msg.payload.as_deref() else {
                        continue;
                    };
                    let sha = msg.sha256.clone().unwrap_or_else(|| sha256_hex(payload));
                    if recent_applied.is_recent(FILE_SUPPRESS_KEY, &sha) {
                        continue;
                    }

                    let name = msg
                        .name
                        .clone()
                        .unwrap_or_else(|| format!("multicliprelay-{}", &sha[..8]));
                    let safe = safe_for_filename(&name);

                    let dir = received_dir();
                    if let Err(e) = tokio::fs::create_dir_all(&dir).await {
                        log::warn!("wl-apply: failed to create received dir {}: {:#}", dir.display(), e);
                        continue;
                    }
                    let sha8 = first_8(&sha).to_string();

                    // If this is a tar bundle, extract into a directory and put that directory into the clipboard.
                    if is_tar_payload(&name, msg.mime.as_deref()) {
                        let stem = safe
                            .trim_end_matches(".tar")
                            .trim_end_matches(".TAR")
                            .to_string();
                        let out_dir = dir.join(format!("{}_{}", sha8, stem));
                        if let Err(e) = tokio::fs::create_dir_all(&out_dir).await {
                            log::warn!("wl-apply: failed to create extract dir {}: {:#}", out_dir.display(), e);
                            continue;
                        }

                        // unpack in a blocking task before touching the clipboard
                        let out_dir2 = out_dir.clone();
                        let payload2 = payload.to_vec();
                        match tokio::task::spawn_blocking(move || unpack_tar_bytes(&payload2, &out_dir2)).await {
                            Ok(Ok(())) => {}
                            Ok(Err(e)) => {
                                log::warn!("wl-apply: unpack tar failed: {:#}", e);
                                continue;
                            }
                            Err(e) => {
                                log::warn!("wl-apply: unpack tar task join failed: {:#}", e);
                                continue;
                            }
                        }

                        // Prevent immediate feedback-loop: wl-apply writes file clipboard formats,
                        // which can trigger wl-watch almost instantly on the same machine.
                        // Use a short wildcard suppress window to ignore any file/text changes.
                        set_file_suppress(&ctx.state_dir, room, "*", Duration::from_millis(1500)).await;
                        set_suppress(
                            &ctx.state_dir,
                            room,
                            "text/plain;charset=utf-8",
                            "*",
                            Duration::from_millis(1500),
                        )
                        .await;
                        set_suppress(
                            &ctx.state_dir,
                            room,
                            "text/plain",
                            "*",
                            Duration::from_millis(1500),
                        )
                        .await;

                        // Ensure "copy folder" semantics across file managers:
                        // expose a *single root directory* in the clipboard.
                        // Some environments may copy a folder as its children (multiple top-level entries).
                        // In that case, we synthesize a wrapper folder and move entries into it.
                        let mut entries = node::transfer_file::list_top_level_items(&out_dir, 5000);

                        let sanitize_component = |s: &str| -> String {
                            let mut out: String = s
                                .chars()
                                .map(|c| match c {
                                    '/' | '\\' | '\0' => '_',
                                    _ => c,
                                })
                                .collect();
                            if out.is_empty() {
                                out = "multicliprelay".to_string();
                            }
                            if out == "." || out == ".." {
                                out = format!("_{}", out);
                            }
                            out
                        };

                        // Prefer the raw tar stem (preserves unicode) rather than `safe_for_filename`.
                        let stem_raw = name
                            .trim_end_matches(".tar")
                            .trim_end_matches(".TAR")
                            .to_string();
                        let wrapper_name = sanitize_component(&stem_raw);

                        // Generic names come from multi-selection without a clear folder intent.
                        // In that case we should preserve multi-item paste semantics (no wrapper).
                        let is_generic_bundle_name = stem_raw.starts_with("multicliprelay-bundle-");

                        async fn move_entry_best_effort(
                            src: &std::path::PathBuf,
                            dst: &std::path::PathBuf,
                        ) {
                            if tokio::fs::rename(src, dst).await.is_ok() {
                                return;
                            }

                            let md = tokio::fs::metadata(src).await;
                            let Ok(md) = md else {
                                return;
                            };

                            if md.is_file() {
                                if tokio::fs::copy(src, dst).await.is_ok() {
                                    let _ = tokio::fs::remove_file(src).await;
                                }
                                return;
                            }

                            if md.is_dir() {
                                let src2 = src.clone();
                                let dst2 = dst.clone();
                                let _ = tokio::task::spawn_blocking(move || {
                                    use walkdir::WalkDir;
                                    std::fs::create_dir_all(&dst2).ok();
                                    for e in WalkDir::new(&src2)
                                        .follow_links(false)
                                        .into_iter()
                                        .filter_map(|e| e.ok())
                                    {
                                        let p = e.path();
                                        let Ok(rel) = p.strip_prefix(&src2) else {
                                            continue;
                                        };
                                        let target = dst2.join(rel);
                                        if e.file_type().is_dir() {
                                            std::fs::create_dir_all(&target).ok();
                                        } else if e.file_type().is_file() {
                                            if let Some(parent) = target.parent() {
                                                std::fs::create_dir_all(parent).ok();
                                            }
                                            std::fs::copy(p, &target).ok();
                                        }
                                    }
                                    std::fs::remove_dir_all(&src2).ok();
                                })
                                .await;
                            }
                        }

                        // Decide how to expose extracted content:
                        // - If it looks like a generic multi-item bundle, keep multi-item semantics.
                        // - Otherwise, prefer a single root directory (wrapper) for folder-copy semantics.
                        let (root_paths, root_name_for_plain) = if entries.is_empty() {
                            (vec![out_dir.clone()], wrapper_name.clone())
                        } else if entries.len() == 1 {
                            let p = entries[0].clone();
                            let n = p
                                .file_name()
                                .and_then(|s| s.to_str())
                                .map(|s| s.to_string())
                                .unwrap_or_else(|| wrapper_name.clone());
                            (vec![p], n)
                        } else if is_generic_bundle_name {
                            // Preserve multi-item paste (e.g. user copied multiple files).
                            let first_name = entries[0]
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("items")
                                .to_string();
                            (entries.clone(), first_name)
                        } else {
                            // Synthesize a wrapper folder and move top-level entries into it.
                            let wrapper = out_dir.join(&wrapper_name);
                            tokio::fs::create_dir_all(&wrapper).await.ok();

                            for src in entries.drain(..) {
                                if src == wrapper {
                                    continue;
                                }
                                let Some(base) = src.file_name().map(|s| s.to_os_string()) else {
                                    continue;
                                };
                                let mut dst = wrapper.join(&base);
                                if tokio::fs::metadata(&dst).await.is_ok() {
                                    // Best-effort collision avoidance.
                                    let b = base.to_string_lossy();
                                    let ts = std::time::SystemTime::now()
                                        .duration_since(std::time::UNIX_EPOCH)
                                        .unwrap_or_default()
                                        .as_millis();
                                    dst = wrapper.join(format!("{}_{}", b, ts));
                                }
                                move_entry_best_effort(&src, &dst).await;
                            }

                            (vec![wrapper], wrapper_name.clone())
                        };

                        // Clipboard payloads.
                        // - Always expose paths via uri-list.
                        // - Avoid providing large/ambiguous text/plain for file bundles to reduce
                        //   file manager paste oddities (esp. KDE/Dolphin). Keep marker mime.
                        let uri_list = build_uri_list(&root_paths);
                        let gnome_list = format!("copy\n{}", uri_list);

                        let items = vec![
                            (
                                "text/plain;charset=utf-8".to_string(),
                                root_name_for_plain.as_bytes().to_vec(),
                            ),
                            (
                                "text/plain".to_string(),
                                root_name_for_plain.as_bytes().to_vec(),
                            ),
                            (URI_LIST_MIME.to_string(), uri_list.as_bytes().to_vec()),
                            (
                                GNOME_COPIED_FILES_MIME.to_string(),
                                gnome_list.as_bytes().to_vec(),
                            ),
                            (
                                APPLIED_MARKER_MIME.to_string(),
                                format!(
                                    "applied\nkind=tar\nsha={}\nname={}\nroot_hint={}\n",
                                    sha, name, root_name_for_plain
                                )
                                .as_bytes()
                                .to_vec(),
                            ),
                        ];

                        if let Err(e) = wl_copy_multi(items).await {
                            log::warn!("wl-apply: wl_copy_multi(tar) failed: {:#}", e);
                            continue;
                        }
                        println!(
                            "received bundle -> {} item(s) ({} bytes)",
                            root_paths.len(),
                            payload.len(),
                        );
                    } else {
                        // Store under a stable hash directory, keeping the original filename.
                        let out_dir = dir.join(&sha8);
                        if let Err(e) = tokio::fs::create_dir_all(&out_dir).await {
                            log::warn!("wl-apply: failed to create file dir {}: {:#}", out_dir.display(), e);
                            continue;
                        }
                        let out_path = out_dir.join(&safe);
                        if let Err(e) = tokio::fs::write(&out_path, payload).await {
                            log::warn!("wl-apply: failed to write received file {}: {:#}", out_path.display(), e);
                            continue;
                        }

                        // Same feedback-loop guard for single-file payloads before touching clipboard.
                        set_file_suppress(&ctx.state_dir, room, "*", Duration::from_millis(1500)).await;
                        set_suppress(
                            &ctx.state_dir,
                            room,
                            "text/plain;charset=utf-8",
                            "*",
                            Duration::from_millis(1500),
                        )
                        .await;
                        set_suppress(
                            &ctx.state_dir,
                            room,
                            "text/plain",
                            "*",
                            Duration::from_millis(1500),
                        )
                        .await;

                        // Write clipboard as file URI + plain path.
                        // NOTE: We can't preserve original remote paths; we point to the local received file.
                        let uri = build_uri_list(&vec![out_path.clone()]);
                        let plain = out_path.to_string_lossy().to_string();
                        if let Err(e) = wl_copy_multi(vec![
                            (
                                "text/plain;charset=utf-8".to_string(),
                                plain.as_bytes().to_vec(),
                            ),
                            (URI_LIST_MIME.to_string(), uri.as_bytes().to_vec()),
                            (
                                APPLIED_MARKER_MIME.to_string(),
                                format!("applied\nkind=file\nsha={}\nname={}\n", sha, name)
                                    .as_bytes()
                                    .to_vec(),
                            ),
                        ])
                        .await
                        {
                            log::warn!("wl-apply: wl_copy_multi(file) failed: {:#}", e);
                            continue;
                        }
                        println!("received file -> {} ({} bytes)", out_path.display(), payload.len());
                    }

                    record_recv(&ctx.device_id, Some(ctx.device_name.clone()), room, relay, &msg).await;
                    set_file_suppress(&ctx.state_dir, room, &sha, Duration::from_secs(2)).await;
                    recent_applied.record(FILE_SUPPRESS_KEY, sha);
                }
                Kind::Join => {}
            }
        }

        tokio::time::sleep(reconnect_backoff).await;
    }
}
