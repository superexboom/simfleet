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
use std::{collections::BTreeMap, sync::Arc};

const EXPIRY_MARGIN_MS: u64 = 5 * 60 * 1000;
/// How long a retired engine's native libraries stay on disk after the site's
/// grace window ends, so a rollback within three days still starts at once.
const EXPIRED_KEEP_MS: u64 = 72 * 3_600_000;

fn valid_id(s: &str) -> bool {
    s.len() == 12 && s.bytes().all(|c| c.is_ascii_hexdigit())
}

#[derive(Default, Clone, Serialize, Deserialize)]
pub struct State {
    pub current: Option<Release>,
    pub waiting_since_ms: Option<u64>,
    /// Engine → the site's latest known `accepted.until` (ms). A library is deleted
    /// only after that instant plus `EXPIRED_KEEP_MS`, so a restart neither
    /// resets nor postpones the clock.
    #[serde(default)]
    deadlines: BTreeMap<String, u64>,
}
impl State {
    pub fn read(paths: &Paths) -> Self {
        let mut state: Self = std::fs::read(paths.dir.join("engine-state.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        if state
            .current
            .as_ref()
            .is_some_and(|r| !valid_id(&r.engine) || !valid_id(&r.wasm) || (!r.data.is_empty() && !valid_id(&r.data)))
        {
            state = Self::default();
        }
        state.deadlines.retain(|id, until| valid_id(id) && *until > 0);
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
        self.record_deadlines(latest);
    }
    fn record_deadlines(&mut self, latest: &Release) {
        for r in &latest.accepted {
            if !valid_id(&r.engine) {
                continue;
            }
            let until = r.until.is_ascii().then(|| crate::sys::parse_iso(&r.until)).flatten();
            if let Some(until) = until.filter(|&t| t > 0) {
                // A cached site response must not shorten an extension.
                let deadline = self.deadlines.entry(r.engine.clone()).or_default();
                *deadline = (*deadline).max(until);
            } else {
                self.deadlines.remove(&r.engine);
            }
        }
        // A rollback cancels the old retirement date.
        self.deadlines.remove(&latest.engine);
    }
    fn settled_on(&self, latest: &Release) -> bool {
        self.waiting_since_ms.is_none()
            && valid_id(&latest.engine)
            && self.current.as_ref().is_some_and(|r| r.engine == latest.engine)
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
pub fn remember(paths: &Paths, rel: &Release) -> Result<State> {
    let mut state = State::read(paths);
    state.observe(rel, rel, crate::sys::now_ms());
    state.save(paths)?;
    Ok(state)
}

/// The hourly site poll can extend deadlines without changing the engine.
/// Do not overwrite an upgrade or another instance's selection.
pub fn refresh_retention(paths: &Paths, latest: &Release, ui: &Ui) -> Result<()> {
    let mut state = State::read(paths);
    if !state.settled_on(latest) {
        return Ok(());
    }
    let previous = state.deadlines.clone();
    state.record_deadlines(latest);
    if previous != state.deadlines {
        state.save(paths)?;
    }
    sweep(paths, &state, latest, crate::sys::now_ms(), ui);
    Ok(())
}

/// Only names emitted for this platform, including the retired sfe1 builds.
/// A backup or experimental library may have exactly the same engine prefix.
fn native_engine_of(name: &str) -> Option<&str> {
    let stem = name.strip_prefix(std::env::consts::DLL_PREFIX)?;
    let id = stem.strip_prefix("wfsim-").unwrap_or(stem).get(..12)?;
    if !valid_id(id) {
        return None;
    }
    let managed = name == work::official_lib_name(id) || ["", "-v3"].into_iter().any(|variant| {
        work::native_lib_names(id, variant).iter().any(|n| n == name)
            || name == work::legacy_native_lib_name(&format!("{id}-sfe1"), variant)
    });
    managed.then_some(id)
}

/// Do not traverse a redirected engines directory or touch linked entries.
fn linked(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    meta.is_symlink()
}

/// A successful refresh is required. While switching versions the installed
/// and served engines can be different, so postpone the entire sweep.
fn sweep(paths: &Paths, state: &State, latest: &Release, now: u64, ui: &Ui) -> (usize, u64) {
    if !state.settled_on(latest) || !paths.engines.symlink_metadata().is_ok_and(|m| m.is_dir() && !linked(&m)) {
        return (0, 0);
    }
    let Ok(entries) = std::fs::read_dir(&paths.engines) else {
        return (0, 0);
    };
    let (mut removed, mut freed) = (0usize, 0u64);
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(engine) = name.to_str().and_then(native_engine_of) else {
            continue;
        };
        let Some(&until) = state.deadlines.get(engine) else {
            continue;
        };
        if engine.eq_ignore_ascii_case(&latest.engine) || now < until.saturating_add(EXPIRED_KEEP_MS) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_file() && !linked(&meta) && std::fs::remove_file(entry.path()).is_ok() {
            removed += 1;
            freed = freed.saturating_add(meta.len());
        }
    }
    if removed > 0 {
        ui.log(format!(
            "{C_GO}[引擎]{C_END} 已过期满 72 小时，清理 {removed} 个旧原生引擎文件，共 {:.1} MB",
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
    let state = remember(paths, &latest)?;
    sweep(paths, &state, &latest, crate::sys::now_ms(), ui);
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
    fn expired_engine_libraries_are_deleted_72_hours_after_their_grace_ends() {
        let paths = temp_paths("sweep");
        let ui = Ui::new();
        let now = crate::sys::now_ms();
        let expired = "aaaaaaaaaaaa";
        let active = rel("cccccccccccc");
        let mut state = State::default();
        state.observe(&active, &active, now);
        state.deadlines.insert(expired.into(), now - EXPIRED_KEEP_MS);
        state.deadlines.insert(active.engine.clone(), now - EXPIRED_KEEP_MS);
        state.deadlines.insert("bbbbbbbbbbbb".into(), now);

        let retired = [
            work::native_lib_name(expired, "-v3"),
            work::legacy_native_lib_name(expired, ""),
            work::official_lib_name(expired),
        ];
        let protected = [
            work::native_lib_name(&active.engine, "-v3"),
            work::native_lib_name("bbbbbbbbbbbb", ""),
            work::official_lib_name("dddddddddddd"),
            work::legacy_native_lib_name("aaaaaaaaaaaa-backup", ""),
        ];
        for file in retired.iter().chain(&protected) {
            std::fs::write(paths.engines.join(file), b"ok").unwrap();
        }
        let gpu = paths.engines.join("gpu");
        std::fs::create_dir(&gpu).unwrap();
        std::fs::write(gpu.join(&retired[0]), b"gpu").unwrap();
        #[cfg(unix)]
        let link = paths.engines.join(work::native_lib_name(expired, ""));
        #[cfg(unix)]
        std::os::unix::fs::symlink(gpu.join(&retired[0]), &link).unwrap();

        assert_eq!(sweep(&paths, &state, &active, now - 1, &ui), (0, 0));
        assert_eq!(sweep(&paths, &state, &rel(expired), now, &ui), (0, 0));
        assert_eq!(sweep(&paths, &state, &active, now, &ui), (3, 6));
        assert!(retired.iter().all(|name| !paths.engines.join(name).exists()));
        assert!(protected.iter().all(|name| paths.engines.join(name).is_file()));
        assert!(gpu.join(&retired[0]).is_file());
        #[cfg(unix)]
        assert!(link.is_symlink());
        std::fs::remove_dir_all(&paths.dir).unwrap();
    }

    #[test]
    fn deadlines_survive_restart_and_a_new_selection() {
        let paths = temp_paths("deadlines");
        let ui = Ui::new();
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
        let saved = latest.accepted.pop().unwrap();
        remember(&paths, &latest).unwrap();
        latest.accepted.push(saved);
        // A stale manifest after an extension cannot retire a library early.
        let name = paths.engines.join(work::official_lib_name(&old.engine));
        std::fs::write(&name, b"kept").unwrap();
        latest.accepted[0].until = crate::sys::iso(now - EXPIRED_KEEP_MS - 1);
        refresh_retention(&paths, &latest, &ui).unwrap();
        assert_eq!(State::read(&paths).deadlines[&old.engine], now + 3_600_000);
        assert!(name.is_file());
        remember(&paths, &old).unwrap();
        assert!(!State::read(&paths).deadlines.contains_key(&old.engine));
        std::fs::remove_dir_all(&paths.dir).unwrap();
    }
}
