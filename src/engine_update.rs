// SPDX-License-Identifier: AGPL-3.0-or-later
//! Persist the selected release and one waiting window for a lagging engine.
use crate::{
    config::{Config, Paths},
    engine::Code,
    net::Net,
    ui::{Ui, C_END, C_GO},
    work::{self, Release},
};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::Arc,
};

const EXPIRY_MARGIN_MS: u64 = 5 * 60 * 1000;
/// How long a retired engine's native libraries stay on disk after the site's
/// grace window ends, so a rollback within three days still starts at once.
pub const EXPIRED_KEEP_MS: u64 = 72 * 3_600_000;
#[derive(Default, Clone, Serialize, Deserialize)]
pub struct State {
    pub current: Option<Release>,
    pub waiting_since_ms: Option<u64>,
    /// Engine → the site's last `accepted.until` (ms). A library is deleted
    /// only after that instant plus `EXPIRED_KEEP_MS`, so a restart neither
    /// resets nor postpones the clock.
    #[serde(default)]
    pub deadlines: BTreeMap<String, u64>,
}
impl State {
    pub fn read(paths: &Paths) -> Self {
        let mut state: Self = std::fs::read(paths.dir.join("engine-state.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let id = |s: &str| s.len() == 12 && s.bytes().all(|c| c.is_ascii_hexdigit());
        if state
            .current
            .as_ref()
            .is_some_and(|r| !id(&r.engine) || !id(&r.wasm) || (!r.data.is_empty() && !id(&r.data)))
        {
            state = Self::default();
        }
        state
            .deadlines
            .retain(|id, until| id.len() == 12 && id.bytes().all(|c| c.is_ascii_hexdigit()) && *until > 0);
        state
    }
    pub fn save(&self, paths: &Paths) -> Result<()> {
        std::fs::create_dir_all(&paths.dir)?;
        let temp = paths.dir.join("engine-state.json.tmp");
        std::fs::write(&temp, serde_json::to_vec(self)?)?;
        std::fs::rename(temp, paths.dir.join("engine-state.json"))?;
        Ok(())
    }
    pub fn observe(&mut self, current: &Release, latest: &Release, now: u64) {
        if self
            .current
            .as_ref()
            .is_none_or(|r| r.engine != current.engine)
        {
            self.waiting_since_ms = None;
        }
        self.current = Some(current.clone());
        if current.engine == latest.engine {
            self.waiting_since_ms = None;
        } else if self.waiting_since_ms.is_none_or(|t| t > now) {
            self.waiting_since_ms = Some(now);
        }
        for r in &latest.accepted {
            if let Some(until) = crate::sys::parse_iso(&r.until) {
                self.deadlines.insert(r.engine.clone(), until);
            }
        }
    }
    pub fn can_wait(&self, current: &Release, latest: &Release, hours: u64, now: u64) -> bool {
        // Do not prolong releases with known stalls while waiting for native PGO.
        if hours == 0 || current.engine == latest.engine
            || current.engine == "c43203504fc4" || work::needs_larkspur_guard(&current.engine) {
            return false;
        }
        if !latest.protocols.is_empty()
            && !latest
                .protocols
                .iter()
                .any(|p| current.protocols.contains(p))
        {
            return false;
        }
        let Some(since) = self.waiting_since_ms else {
            return false;
        };
        if now.saturating_sub(since) >= hours.saturating_mul(3_600_000) {
            return false;
        }
        latest.accepted.iter().any(|r| {
            r.engine == current.engine && !r.join
                && crate::sys::parse_iso(&r.until)
                    .is_some_and(|until| until > now.saturating_add(EXPIRY_MARGIN_MS))
        })
    }
}
pub fn remember(paths: &Paths, rel: &Release) -> Result<()> {
    let mut state = State::read(paths);
    state.current = Some(rel.clone());
    state.waiting_since_ms = None;
    state.save(paths)
}

/// The engine whose native library this file is, if it is one of ours:
/// `{engine}.dll`, `{engine}-v3.dll`, `{engine}-sfe2.dll` and WFSim's own
/// `wfsim-{engine}.dll`, with each platform's extension. GPU-tuned libraries
/// live under `engines/gpu` and have their own lifecycle.
fn native_engine_of(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let stem = [".dll", ".dylib", ".so"]
        .iter()
        .find_map(|ext| name.strip_suffix(ext))?;
    let stem = stem.strip_prefix("lib").unwrap_or(stem);
    let stem = stem.strip_prefix("wfsim-").unwrap_or(stem);
    let id = stem.split('-').next()?;
    (id.len() == 12 && id.bytes().all(|c| c.is_ascii_hexdigit())).then(|| id.to_string())
}

/// Delete the native libraries (baseline and `-v3`/AVX2 alike) of engines
/// whose acceptance ended more than `EXPIRED_KEEP_MS` ago. The served engine,
/// the one computing right now, and engines with no recorded deadline stay.
pub fn sweep(paths: &Paths, state: &State, latest: &Release, in_use: &str, ui: &Ui) -> (usize, u64) {
    let now = crate::sys::now_ms();
    let Ok(entries) = std::fs::read_dir(&paths.engines) else {
        return (0, 0);
    };
    let (mut removed, mut freed) = (0usize, 0u64);
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let Some(engine) = native_engine_of(&entry.path()) else {
            continue;
        };
        if engine == latest.engine || engine == in_use {
            continue;
        }
        let Some(&until) = state.deadlines.get(&engine) else {
            continue;
        };
        if now < until.saturating_add(EXPIRED_KEEP_MS) {
            continue;
        }
        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        if std::fs::remove_file(entry.path()).is_ok() {
            removed += 1;
            freed = freed.saturating_add(size);
        }
    }
    if removed > 0 {
        ui.log(format!(
            "{C_GO}[引擎]{C_END} 已过期超过 72 小时，删除 {removed} 个旧原生引擎文件，释放 {:.1} MB",
            freed as f64 / 1e6
        ));
    }
    (removed, freed)
}
fn local_native(paths: &Paths, rel: &Release) -> bool {
    work::native_variants().iter().any(|v| {
        work::native_lib_names(&rel.engine, v)
            .into_iter()
            .any(|name| paths.engines.join(name).exists())
    })
}
fn optimized(code: &Arc<Code>, cfg: &Config) -> bool {
    code.native.as_ref().is_some_and(|n| {
        !n.official && (!cfg.native_riven || optimizer_pending_or_ready(n.has_optimize(), n.riven_state()))
    })
}

// Board validation has already passed. Search validation stays asynchronous;
// the dispatcher separately gates native riven tasks on a successful verdict.
fn optimizer_pending_or_ready(has_optimize: bool, state: u8) -> bool {
    has_optimize && matches!(state, 1 | 2)
}
pub struct Prepared {
    pub release: Release,
    pub code: Option<Arc<Code>>,
    pub waiting_since_ms: Option<u64>,
}

pub fn prepare(
    net: &Net,
    paths: &Paths,
    cfg: &Config,
    ui: &Ui,
    current: &Release,
    old_optimized: bool,
    force: bool,
) -> Result<Prepared> {
    let latest = work::fetch_release(net)?;
    let now = crate::sys::now_ms();
    let mut state = State::read(paths);
    state.observe(current, &latest, now);
    sweep(paths, &state, &latest, &current.engine, ui);
    state.save(paths)?;
    let wait = !force
        && cfg.native_engine
        && old_optimized
        && state.can_wait(current, &latest, cfg.native_wait_hours, now);
    if wait && !local_native(paths, &latest) && !work::ours_published(net, cfg, &latest) {
        return Ok(Prepared {
            release: latest,
            code: None,
            waiting_since_ms: state.waiting_since_ms,
        });
    }
    let code = work::load_code(net, paths, cfg, ui, &latest)?;
    if wait && !optimized(&code, cfg) {
        return Ok(Prepared {
            release: latest,
            code: None,
            waiting_since_ms: state.waiting_since_ms,
        });
    }
    Ok(Prepared {
        release: latest,
        code: Some(code),
        waiting_since_ms: state.waiting_since_ms,
    })
}

pub fn startup(
    net: &Net,
    paths: &Paths,
    cfg: &Config,
    ui: &Ui,
    latest: Release,
) -> Result<(Release, Arc<Code>)> {
    let mut state = State::read(paths);
    if let Some(old) = state
        .current
        .clone()
        .filter(|r| r.engine != latest.engine && cfg.native_engine && !local_native(paths, &latest) && local_native(paths, r))
    {
        state.observe(&old, &latest, crate::sys::now_ms());
        sweep(paths, &state, &latest, &old.engine, ui);
        state.save(paths)?;
        if state.can_wait(&old, &latest, cfg.native_wait_hours, crate::sys::now_ms()) {
            if let Ok(code) = work::load_code(net, paths, cfg, ui, &old) {
                if optimized(&code, cfg) {
                    ui.log(format!("[引擎] 继续使用已验证原生引擎 {}；新版本 {} 的原生构建会在后台检查，最多等待 {} 小时",old.engine,latest.engine,cfg.native_wait_hours));
                    return Ok((old, code));
                }
            }
        }
    }
    let code = work::load_code(net, paths, cfg, ui, &latest)?;
    let mut state = State::read(paths);
    state.observe(&latest, &latest, crate::sys::now_ms());
    sweep(paths, &state, &latest, &latest.engine, ui);
    state.save(paths)?;
    Ok((latest, code))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn rel(id: &str) -> Release {
        Release {
            engine: id.into(),
            wasm: "abcd".into(),
            data: String::new(),
            protocols: vec![8],
            accepted: vec![],
        }
    }
    #[test]
    fn pending_riven_validation_does_not_block_board_startup() {
        assert!(optimizer_pending_or_ready(true, 1));
        assert!(optimizer_pending_or_ready(true, 2));
        assert!(!optimizer_pending_or_ready(true, 3));
        assert!(!optimizer_pending_or_ready(false, 1));
    }

    #[test]
    fn deadline_survives_new_upstream_versions_and_serialization() {
        let now = crate::sys::parse_iso("2026-10-22T00:00:00Z").unwrap();
        let old = rel("old");
        let mut latest = rel("new");
        latest.accepted.push(work::Accepted {
            engine: "old".into(),
            until: crate::sys::iso(now + 72 * 3_600_000),
            join: false,
        });
        let mut s = State::default();
        s.observe(&old, &latest, now);
        assert!(s.can_wait(&old, &latest, 48, now));
        // The same expiry can now describe witness-only work. Read the wire
        // shape: an older saved manifest without `join` stays compatible.
        let mut manifest = serde_json::json!({"engine":"new", "wasm":"a", "accepted":[{"engine":"old", "until":latest.accepted[0].until}]});
        assert!(s.can_wait(&old, &work::parse_release(&manifest).unwrap(), 48, now));
        manifest["accepted"][0]["join"] = serde_json::json!(true);
        assert!(!s.can_wait(&old, &work::parse_release(&manifest).unwrap(), 48, now));
        latest.engine = "newer".into();
        s.observe(&old, &latest, now + 24 * 3_600_000);
        s = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert!(s.can_wait(&old, &latest, 48, now + 47 * 3_600_000));
        assert!(!s.can_wait(&old, &latest, 48, now + 48 * 3_600_000));
        assert!(!s.can_wait(&old, &latest, 0, now));
        latest.accepted.clear();
        assert!(!s.can_wait(&old, &latest, 48, now));
        for id in ["c43203504fc4", "61c6659692b7", "d10c297354c8", "ad8feed2670b"] {
            let unsafe_old = rel(id);
            latest.accepted.push(work::Accepted { engine: unsafe_old.engine.clone(), until: crate::sys::iso(now + 72 * 3_600_000), join: false });
            s.observe(&unsafe_old, &latest, now);
            assert!(!s.can_wait(&unsafe_old, &latest, 48, now));
        }
    }
    #[test]
    fn grace_expiry_and_invalid_dates_override_wait() {
        let now = crate::sys::now_ms();
        let old = rel("old");
        let mut latest = rel("new");
        let mut s = State::default();
        s.observe(&old, &latest, now);
        for until in [
            "invalid".into(),
            crate::sys::iso(now - 1),
            crate::sys::iso(now + EXPIRY_MARGIN_MS),
        ] {
            latest.accepted = vec![work::Accepted {
                engine: "old".into(),
                until,
                join: false,
            }];
            assert!(!s.can_wait(&old, &latest, 48, now));
        }
        s.observe(&latest, &latest, now);
        assert!(s.waiting_since_ms.is_none());
    }

    fn temp_paths(tag: &str) -> Paths {
        let dir = std::env::temp_dir().join(format!("simfleet-{tag}-{}", crate::sys::random_hex(6)));
        std::fs::create_dir_all(dir.join("engines")).unwrap();
        Paths {
            config: dir.join("simfleet.toml"),
            cache: dir.join("cache"),
            engines: dir.join("engines"),
            dir,
        }
    }

    #[test]
    fn native_library_names_yield_their_engine() {
        for (name, engine) in [
            ("abcdefabcdef.dll", Some("abcdefabcdef")),
            ("abcdefabcdef-v3.dll", Some("abcdefabcdef")),
            ("abcdefabcdef-sfe2.dll", Some("abcdefabcdef")),
            ("abcdefabcdef-sfe2-v3.dll", Some("abcdefabcdef")),
            ("wfsim-abcdefabcdef.dll", Some("abcdefabcdef")),
            ("libabcdefabcdef-v3.so", Some("abcdefabcdef")),
            ("libabcdefabcdef.dylib", Some("abcdefabcdef")),
            ("abcdefabcdef-v3.dll.part", None),
            ("notes.txt", None),
        ] {
            assert_eq!(native_engine_of(Path::new(name)).as_deref(), engine, "{name}");
        }
    }

    #[test]
    fn expired_engine_libraries_are_deleted_72_hours_after_their_grace_ends() {
        let paths = temp_paths("sweep");
        let write = |name: &str, len: usize| {
            std::fs::write(paths.engines.join(name), vec![0u8; len]).unwrap();
        };
        // Acceptance ended 73 hours ago: the baseline and the AVX2 build go.
        write("aaaaaaaaaaaa.dll", 100);
        write("aaaaaaaaaaaa-v3.dll", 200);
        // Acceptance ended just now, plus 72 hours of grace: kept.
        write("bbbbbbbbbbbb-sfe2-v3.dll", 300);
        // Served now, computing now, or retired before we ever saw its
        // deadline: never deleted.
        write("cccccccccccc-v3.dll", 400);
        write("ffffffffffff.dll", 500);
        write("dddddddddddd-sfe2.dll", 600);
        std::fs::write(paths.engines.join("notes.txt"), b"x").unwrap();

        let now = crate::sys::now_ms();
        let latest = rel("cccccccccccc");
        let mut state = State::default();
        state.deadlines.insert("aaaaaaaaaaaa".into(), now - EXPIRED_KEEP_MS - 1);
        state.deadlines.insert("bbbbbbbbbbbb".into(), now);
        state.deadlines.insert("cccccccccccc".into(), now - EXPIRED_KEEP_MS - 1);
        state.deadlines.insert("ffffffffffff".into(), now - EXPIRED_KEEP_MS - 1);

        let (removed, freed) = sweep(&paths, &state, &latest, "ffffffffffff", &Ui::new());
        assert_eq!((removed, freed), (2, 300));
        for gone in ["aaaaaaaaaaaa.dll", "aaaaaaaaaaaa-v3.dll"] {
            assert!(!paths.engines.join(gone).exists(), "{gone}");
        }
        for kept in [
            "bbbbbbbbbbbb-sfe2-v3.dll",
            "cccccccccccc-v3.dll",
            "ffffffffffff.dll",
            "dddddddddddd-sfe2.dll",
            "notes.txt",
        ] {
            assert!(paths.engines.join(kept).exists(), "{kept}");
        }
        let _ = std::fs::remove_dir_all(&paths.dir);
    }

    #[test]
    fn deadlines_survive_restart_and_a_new_selection() {
        let paths = temp_paths("deadlines");
        let now = crate::sys::now_ms();
        let mut old = rel("aaaaaaaaaaaa");
        old.wasm = "111111111111".into();
        let mut latest = rel("bbbbbbbbbbbb");
        latest.wasm = "222222222222".into();
        latest.accepted.push(work::Accepted {
            engine: old.engine.clone(),
            until: crate::sys::iso(now + 3_600_000),
            join: false,
        });
        let mut state = State::default();
        state.observe(&old, &latest, now);
        state.save(&paths).unwrap();
        assert_eq!(
            State::read(&paths).deadlines.get(&old.engine).copied(),
            Some(now + 3_600_000)
        );
        // Switching engines (the same call `take_engine` makes) keeps the
        // deadline, so the cleanup clock is not reset by a restart.
        remember(&paths, &latest).unwrap();
        assert_eq!(
            State::read(&paths).deadlines.get(&old.engine).copied(),
            Some(now + 3_600_000)
        );
        // Entries that cannot be a real engine id or expiry are dropped.
        std::fs::write(
            paths.dir.join("engine-state.json"),
            br#"{"current":null,"deadlines":{"nothex":1,"aaaaaaaaaaaa":0,"bbbbbbbbbbbb":7}}"#,
        )
        .unwrap();
        let saved = State::read(&paths).deadlines;
        assert_eq!(saved.len(), 1);
        assert_eq!(saved.get("bbbbbbbbbbbb").copied(), Some(7));
        let _ = std::fs::remove_dir_all(&paths.dir);
    }
}
