// SPDX-License-Identifier: GPL-3.0-only
//! `client-turret`: the real client mounts a stock turret on mp_backlot, driven through the control channel. The
//! player spawns with a class that carries two primaries, is put behind a turret (`devtele`, setup), and the HUD must
//! draw the gun's own use hint, not the swap or pickup text of a weapon on the floor, with the gun's own icon. Holding the key bound to
//! `+activate` must mount the gun, the drop hint must draw by the same rule, turning past either end of
//! the arc must stop at the edge without being thrown back, the camera must be at
//! the gun's `tag_player` with the carried weapon put away, and using again must let go. Needs a
//! display and the install; skips without.
use super::client_flythrough::locate_client;
use super::client_hardpoint::join;
use super::client_models::no_display;
use super::client_objective::server_cvar_until;
use crate::control::Driven;
use crate::stage::{StageCtx, StageReport, Status};
use serde_json::{Value, json};
use std::io;
use std::time::{Duration, Instant};

const NAME: &str = "client-turret";
const ARGS: &[&str] = &[
    "--map",
    "mp_backlot",
    "--listen",
    "--gametype",
    "war",
    "--bots",
    "2",
    "--no-autojoin",
    "--duration",
    "240",
];
/// How far behind the gun to try to stand: what is walkable differs per turret.
const BACK: [f64; 5] = [50.0, 60.0, 70.0, 40.0, 80.0];

/// Why the drawn hint (`hud.report.cursor_hint`) is not a mounted gun's, or `None`.
fn hint_problem(hint: &Value) -> Option<String> {
    let text = |k: &str| hint[k].as_str().unwrap_or_default();
    if matches!(text("icon"), "" | "hint_usable") {
        return Some(format!(
            "the icon was {:?}, not the gun's own",
            text("icon")
        ));
    }
    let key = text("key").trim_start_matches('&');
    if text("drawn").is_empty() || key.is_empty() {
        return Some("no hint text was drawn".into());
    }
    [
        "PLATFORM_SWAPWEAPONS",
        "PLATFORM_PICKUPNEWWEAPON",
        "PLATFORM_THROWBACKGRENADE",
    ]
    .contains(&key)
    .then(|| format!("the hint was {key}, the text of a weapon on the floor"))
}

/// Why the view of a mounted player (`player`) is not the turret's, or `None`: the camera belongs at the gun's
/// `tag_player`, and the carried weapon is put away.
fn view_problem(player: &Value) -> Option<String> {
    let at = |k: &str| -> Option<[f64; 3]> {
        let v = player[k].as_array()?;
        Some([
            v.first()?.as_f64()?,
            v.get(1)?.as_f64()?,
            v.get(2)?.as_f64()?,
        ])
    };
    let (Some(eye), Some(seat)) = (at("eye"), at("turret_eye")) else {
        return Some("the client found no seat on the turret".into());
    };
    if eye.iter().zip(seat).any(|(a, b)| (a - b).abs() > 0.1) {
        return Some(format!(
            "the camera is at {eye:?}, not at the seat {seat:?}"
        ));
    }
    (player["gun_drawn"] != json!(false))
        .then(|| "the carried weapon is drawn on the turret".into())
}

/// The spots behind every turret of the map, `[x, y, z]`.
fn spots(c: &mut Driven) -> Result<Vec<[f64; 3]>, String> {
    let r = c.ask(json!({"cmd": "server", "op": "state", "what": "entities"}))?;
    let list = r["value"]
        .as_array()
        .ok_or("the listen server answered with no entity list")?;
    let mut out = Vec::new();
    for e in list {
        if !matches!(e["classname"].as_str(), Some("misc_turret" | "misc_mg42")) {
            continue;
        }
        let at = |i: usize| e["origin"][i].as_f64().unwrap_or_default();
        let yaw = e["angles"][1].as_f64().unwrap_or_default().to_radians();
        out.extend(BACK.map(|b| [at(0) - b * yaw.cos(), at(1) - b * yaw.sin(), at(2) + 1.0]));
    }
    if out.is_empty() {
        return Err("mp_backlot has no turret".into());
    }
    Ok(out)
}

/// Puts the player behind a turret, spot by spot, until a hint is drawn there; returns it.
fn stand_behind(c: &mut Driven) -> Result<Value, String> {
    let spots = spots(c)?;
    // The match's opening countdown freezes the player, who is shown no hint until it is over.
    let end = Instant::now() + Duration::from_secs(60);
    for [x, y, z] in spots.iter().cycle() {
        c.console(&format!("devtele human {x} {y} {z}"))?;
        c.pause(Duration::from_secs(1))?;
        let hint = c.lookup("hud.report.cursor_hint")?;
        if hint["drawn"].as_str().is_some_and(|t| !t.is_empty()) {
            return Ok(hint);
        }
        if Instant::now() > end {
            break;
        }
    }
    Err("no hint was drawn behind any turret".into())
}

/// Holds `+activate` until the player is (`on`) or is no longer on the turret.
fn use_gun(c: &mut Driven, on: bool, what: &str) -> Result<(), String> {
    c.bind("+activate", "down")?;
    let r = c.until(
        json!({"player.on_turret": on}),
        Duration::from_secs(10),
        what,
    );
    c.bind("+activate", "up")?;
    r.map(|_| ())
}

/// Pushes the mouse one way until long after the gun's arc has ended; the yaw of every look on the way.
fn push(c: &mut Driven, dx: f64) -> Result<Vec<f64>, String> {
    let mut yaws = Vec::new();
    for _ in 0..40 {
        c.ask(json!({"cmd": "mouse", "dx": dx, "dy": 0.0}))?;
        let yaw = c.lookup("player.aim_angles")?[1]
            .as_f64()
            .ok_or("the player has no aim")?;
        yaws.push(yaw);
    }
    Ok(yaws)
}

/// Why a view pushed one way (`yaws`) did not come to rest at the edge of the arc, or `None`: it must turn, never
/// turn back, and end still.
fn edge_problem(yaws: &[f64]) -> Option<String> {
    let step = |w: &[f64]| (w[1] - w[0] + 180.0).rem_euclid(360.0) - 180.0;
    let steps: Vec<f64> = yaws.windows(2).map(step).collect();
    let total: f64 = steps.iter().sum();
    if total.abs() < 20.0 {
        return Some(format!("the view turned {total:.1} degrees only"));
    }
    let back = steps
        .iter()
        .map(|s| -s * total.signum())
        .fold(0.0, f64::max);
    if back > 0.1 {
        return Some(format!(
            "the view was thrown back {back:.2} degrees at the edge"
        ));
    }
    let tail = steps
        .iter()
        .rev()
        .take(20)
        .fold(0.0f64, |m, s| m.max(s.abs()));
    (tail > 0.1).then(|| format!("the view still moved {tail:.2} degrees a look at the edge"))
}

/// The match, step by step; `Ok` carries what the finished run fell short of.
fn drive(c: &mut Driven) -> Result<Vec<String>, String> {
    let mut problems = Vec::new();
    join(c, "auto_assign", "Assault")?;
    c.step("bots idle (setup)", |c| {
        c.console("set bot_idle 1")?;
        server_cvar_until(c, "bot_idle", "1", Duration::from_secs(5))
    })?;
    let hint = c.step("behind the turret (setup: devtele)", stand_behind)?;
    c.capture("use-hint")?;
    problems.extend(hint_problem(&hint).map(|p| format!("behind the turret: {p}")));
    c.step("hold +activate to mount", |c| {
        use_gun(c, true, "holding +activate never mounted the turret")
    })?;
    c.pause(Duration::from_secs(1))?;
    let hint = c.lookup("hud.report.cursor_hint")?;
    c.capture("drop-hint")?;
    problems.extend(view_problem(&c.state("player")?));
    problems.extend(hint_problem(&hint).map(|p| format!("on the turret: {p}")));
    // The player mounts facing anywhere in the arc: from one edge the way to the other is all of it.
    push(c, -100.0)?;
    for (side, dx) in [("right", 100.0), ("left", -100.0)] {
        let yaws = c.step(&format!("turn {side} past the arc"), |c| push(c, dx))?;
        problems.extend(edge_problem(&yaws).map(|p| format!("turning {side}: {p}")));
    }
    c.step("use again to let go", |c| {
        use_gun(c, false, "using again never let the gunner go")
    })?;
    Ok(problems)
}

pub fn run(ctx: &StageCtx) -> io::Result<StageReport> {
    let Some(client) = locate_client() else {
        return Ok(StageReport::new(NAME, Status::Skipped)
            .with_reason("cod4e client binary not found next to the harness"));
    };
    let Some(install) = &ctx.install else {
        return Ok(StageReport::new(NAME, Status::Skipped).with_reason("no install"));
    };
    if let Some(r) = no_display(&client, NAME)? {
        return Ok(r);
    }
    let dir = ctx.dir.join("turret");
    let mut out = StageReport::new(NAME, Status::Passed);
    let mut c = match Driven::start(&client, install, &dir, ARGS) {
        Ok(c) => c,
        Err(e) => return Ok(out.with_status(Status::Failed).with_reason(e)),
    };
    let result = drive(&mut c);
    let kept = c.report("state.json", &["player", "hud", "console"]);
    let status = c.finish(Duration::from_secs(30));
    out.files.extend(
        [
            "turret/state.json",
            "turret/use-hint.png",
            "turret/drop-hint.png",
        ]
        .map(String::from),
    );
    let mut problems = result.unwrap_or_else(|e| vec![e]);
    if let Err(e) = kept {
        problems.push(format!("the run's state was not kept: {e}"));
    }
    if !status.is_some_and(|s| s.success()) {
        problems.push(format!("the client did not exit successfully: {status:?}"));
    }
    if !problems.is_empty() {
        return Ok(out
            .with_status(Status::Failed)
            .with_reason(problems.join("; ")));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gunner_looks_from_the_seat_with_no_weapon_in_hand() {
        let view = |z: f64, gun: bool| {
            view_problem(
                &json!({"eye": [1.0, 2.0, z], "turret_eye": [1.0, 2.0, 3.0], "gun_drawn": gun}),
            )
        };
        assert_eq!(view(3.0, false), None);
        assert!(view(-9.0, false).is_some());
        assert!(view(3.0, true).is_some());
        assert!(view_problem(&json!({"eye": [1.0, 2.0, 3.0], "gun_drawn": false})).is_some());
    }

    #[test]
    fn a_view_thrown_back_at_the_edge_is_named() {
        let ramp = |end: &[f64]| {
            let mut v: Vec<f64> = (0..30).map(f64::from).collect();
            v.extend(end.iter().cycle().take(40));
            edge_problem(&v)
        };
        assert_eq!(ramp(&[30.0]), None);
        assert!(ramp(&[35.0, 30.0]).is_some_and(|p| p.contains("thrown back")));
        assert!(edge_problem(&[1.0; 50]).is_some());
    }

    #[test]
    fn a_floor_weapons_text_is_not_a_turrets_hint() {
        let hint = |key: &str, drawn: &str| {
            hint_problem(&json!({"key": key, "drawn": drawn, "icon": "hud_icon_gun"}))
        };
        assert!(
            hint_problem(&json!({"key": "GUN_USE", "drawn": "Use", "icon": "hint_usable"}))
                .is_some()
        );
        assert_eq!(hint("GUN_USE", "Use the gun"), None);
        assert!(hint("&PLATFORM_SWAPWEAPONS", "Swap").is_some());
        assert!(hint("&PLATFORM_PICKUPNEWWEAPON", "Pick up").is_some());
        assert!(hint("GUN_USE", "").is_some());
        assert!(hint_problem(&Value::Null).is_some());
    }
}
