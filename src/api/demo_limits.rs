//! The demo engine's share limits, queue extras, rate-limit rules and Quiet mode limits: kept
//! and shown, the limits in effect worked out the engine's way (`bolttorrent_core::share`).

use anyhow::bail;

use super::{Call, DemoBackend, State};
use crate::api::{
    EngineSettings, Kind, LimitChoice, PeerRules, SeedLimits, ShareAction, ShareSettings, ShareTry,
    Torrent,
};

/// The made-up torrents' own choices: downloads follow the global limits unless they have a
/// ratio of their own; Air has none.
pub(super) fn demo_share(intake: bool, ratio: Option<f32>) -> SeedLimits {
    if !intake {
        return SeedLimits {
            ratio: LimitChoice::Unlimited,
            seed_time_mins: LimitChoice::Unlimited,
            inactive_mins: LimitChoice::Unlimited,
            action: None,
        };
    }
    SeedLimits {
        ratio: match ratio {
            Some(r) if (r - 2.0).abs() > 0.01 => LimitChoice::Own(r),
            _ => LimitChoice::Global,
        },
        ..SeedLimits::default()
    }
}

/// A value set from the older calls (`set_ratio`, `set_seed_limits`): its own, or none.
pub(super) fn own_or_none<T>(v: Option<T>) -> LimitChoice<T> {
    v.map_or(LimitChoice::Unlimited, LimitChoice::Own)
}

/// The limits in effect of `t`, from its choices and the settings (Air takes no global one and
/// never removes).
pub(super) fn resolve(t: &mut Torrent, s: &EngineSettings) {
    let air = t.kind == Kind::Air;
    fn pick<T: Copy>(air: bool, c: LimitChoice<T>, global: Option<T>) -> Option<T> {
        match c {
            LimitChoice::Global if air => None,
            LimitChoice::Global => global,
            LimitChoice::Unlimited => None,
            LimitChoice::Own(v) => Some(v),
        }
    }
    t.ratio_limit = pick(air, t.share.ratio, s.default_ratio_limit);
    t.seed_time_limit_mins = pick(air, t.share.seed_time_mins, s.default_seed_time_mins);
    t.inactive_limit_mins = pick(air, t.share.inactive_mins, s.share.inactive_mins);
    let action = t.share.action.unwrap_or(if air {
        ShareAction::Stop
    } else {
        s.share.action
    });
    t.share_action = match action {
        ShareAction::Remove | ShareAction::RemoveWithFiles if air => ShareAction::Stop,
        a => a,
    };
}

impl State {
    /// Works the limits in effect out again after the global ones changed.
    pub(super) fn resolve_shares(&mut self) {
        let settings = self.settings.clone();
        for t in &mut self.torrents {
            resolve(&mut t.t, &settings);
        }
    }
}

impl DemoBackend {
    /// As the engine, from what the demo knows: the finished downloads whose ratio got there.
    pub(super) fn demo_would_remove(&self, limits: ShareTry) -> Call<Vec<(String, bool)>> {
        self.now(|s| {
            let mut next = s.settings.clone();
            next.share = limits.share;
            next.default_ratio_limit = limits.ratio;
            let due = |t: &Torrent| {
                let ratio = t.uploaded_bytes as f64 / t.selected_bytes.max(1) as f64;
                let got = t.ratio_limit.is_some_and(|r| ratio >= f64::from(r) - 0.005);
                (t.kind == Kind::Intake && t.finished && got && t.share_action.removes())
                    .then_some(t.share_action)
            };
            let mut out = Vec::new();
            for t in &s.torrents {
                let mut then = t.t.clone();
                resolve(&mut then, &next);
                if let Some(a) = due(&then)
                    && due(&t.t) != Some(a)
                {
                    out.push((then.info_hash, a == ShareAction::RemoveWithFiles));
                }
            }
            Ok(out)
        })
    }

    pub(super) fn demo_share_settings(&self, share: ShareSettings) -> Call<()> {
        self.now(|s| {
            if share.max_active_torrents == Some(0) {
                bail!("Maximum active torrents must be at least 1. Leave it empty for no limit");
            }
            s.settings.share = share;
            s.resolve_shares();
            s.emit();
            Ok(())
        })
    }

    pub(super) fn demo_peer_rules(&self, rules: PeerRules) -> Call<()> {
        self.now(|s| {
            s.settings.rules = rules;
            s.emit();
            Ok(())
        })
    }

    pub(super) fn demo_alt_limits(&self, up_kib: Option<u32>, down_kib: Option<u32>) -> Call<()> {
        self.now(|s| {
            s.settings.alt.up_kib = up_kib.filter(|&k| k > 0);
            s.settings.alt.down_kib = down_kib.filter(|&k| k > 0);

            s.emit();
            Ok(())
        })
    }

    pub(super) fn demo_share_limits(&self, hash: &str, limits: SeedLimits) -> Call<()> {
        self.now(|s| {
            let settings = s.settings.clone();
            let t = s.find(hash)?;
            if t.t.kind == Kind::Air
                && matches!(
                    limits.action,
                    Some(ShareAction::Remove | ShareAction::RemoveWithFiles)
                )
            {
                bail!("Air never removes your releases. Choose to stop seeding or super seeding");
            }
            t.t.share = limits;
            resolve(&mut t.t, &settings);
            s.emit();
            Ok(())
        })
    }
}
