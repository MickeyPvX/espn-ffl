//! Waiver command: the claims to submit this week, in priority order.
//!
//! Each claim is the add/drop that most improves your chance of winning this week's matchup,
//! counting both what the add does for your lineup and what it keeps from your opponent's
//! (a player you claim is one they can't start against you, a player you drop is one they
//! can), assuming the claims above it
//! went through, plus a backup in case its free agent is taken by another team first. A
//! backup drops the same player as its claim: ESPN processes claims in order and cancels one
//! whose drop player is already gone, so the backup only goes through if the claim above it
//! failed.
//!
//! Every player on the roster outside the IR slot is a drop candidate, benched and injured
//! players included. Guard rails: every claim keeps a full team (no starting slot the roster
//! could fill before is left unfillable); a swap is never offered if it would cost projected
//! starting-lineup points over the rest of the season (playoffs included); a player who is out this week
//! (out, doubtful or on injured reserve) is judged on the weeks after this one only, since
//! his zero this week says nothing about his value; a player on bye is only dropped when the
//! swap gains at least [`BYE_DROP_GAIN_PER_WEEK`] starting-lineup points a week after this
//! one; and free agents who are injured (questionable included) or on bye are never
//! suggested as adds.

use std::collections::{HashMap, HashSet};

use serde::Serialize;

use crate::{
    cli::types::position::{unfilled_slots, SLOT_BENCH, SLOT_IR},
    espn::{
        compute::infer_bye_week,
        http::{get_player_data, PlayerDataRequest},
        matchup::{best_win_probability, max_projection_lineup, LineupPlayer},
        types::Player,
    },
    Position, Result, Season, Week,
};

use super::matchup::MatchupContext;

/// Free agents per position given the full add/drop evaluation, chosen by projected points.
const SHORTLIST_PER_POSITION: usize = 12;

/// Rest-of-season starting-lineup points a swap may cost and still be offered.
const SEASON_TOLERANCE: f64 = 0.5;

/// This-week scores closer than this are treated as equal when choosing a drop.
const WEEK_TIE: f64 = 1e-6;

/// Projected starting-lineup points a week, over the weeks after this one, that dropping a
/// player on bye must gain. A bye makes any healthy pickup look better this week, so only a
/// clear rest-of-season upgrade justifies the cut.
const BYE_DROP_GAIN_PER_WEEK: f64 = 3.0;

/// Most blocks listed: each one costs a bench player.
const MAX_BLOCKS: usize = 3;

/// Win probability the listed blocks must deny together to be worth showing.
const MIN_BLOCK_TOTAL: f64 = 0.01;

/// Injury designations that mean a player will (likely) not play this week.
const OUT_THIS_WEEK: [&str; 3] = ["OUT", "DOUBTFUL", "INJURY_RESERVE"];

/// Parameters for the waivers command.
#[derive(Debug, Clone)]
pub struct WaiversParams {
    pub league_id: Option<crate::LeagueId>,
    pub season: Season,
    pub week: Week,
    pub team: Option<String>,
    pub team_id: Option<u32>,
    pub positions: Option<Vec<Position>>,
    /// Maximum number of claims to list.
    pub top: usize,
    /// Backups to list under each claim.
    pub backups: usize,
    /// Last week counted for the season column; defaults to the league's final week, playoffs included.
    pub through_week: Option<Week>,
    pub refresh: bool,
    pub as_json: bool,
}

/// A roster member while planning: one of your players, or a free agent you claimed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Member {
    Mine(usize),
    Free(usize),
}

/// How good a roster is: this week's objective (win probability, or projected points when
/// there is no matchup), projected starting-lineup points through the season, and the part
/// of those points after this week.
#[derive(Debug, Clone, Copy, PartialEq)]
struct RosterScore {
    week: f64,
    season: f64,
    future: f64,
}

/// When a roster member may be cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DropRule {
    /// Locked into this week's lineup.
    Never,
    /// Judged on the whole season, this week included.
    Normal,
    /// Out this week: judged on the weeks after this one only.
    Out,
    /// On bye: only for a large gain in the weeks after this one.
    Bye,
}

/// One planned claim, as indices into the free agents and the roster at that point.
#[derive(Debug, Clone, PartialEq)]
struct PlannedClaim {
    add: usize,
    drop: Option<Member>,
    before: RosterScore,
    after: RosterScore,
    /// This week's objective you would lose if this week's opponent got `add` instead,
    /// beyond what their next-best pickup would cost you.
    denied: f64,
    /// Fallback adds at the same position with the same drop, best first: each assumes `add`
    /// and the backups above it were taken by other teams. Each carries its own `denied`.
    backups: Vec<(usize, RosterScore, f64)>,
}

/// What the planner needs to know about the league, roster and free agents.
trait ClaimModel {
    fn free_agents(&self) -> usize;
    /// When this member may be cut.
    fn drop_rule(&self, member: Member) -> DropRule;
    /// Weeks after this one counted in [`RosterScore::future`].
    fn future_weeks(&self) -> usize;
    /// Long-term value, to cut the weakest of otherwise equal drops.
    fn value(&self, member: Member) -> f64;
    /// Whether a free agent plays the same position as a roster member (like-for-like swap).
    fn same_position(&self, add: usize, member: Member) -> bool;
    fn score(&self, roster: &[Member]) -> RosterScore;
    /// How much this week's objective would fall if this week's opponent added `player`
    /// (a free agent, or one you cut) to their lineup options. Zero without a matchup.
    fn threat(&self, roster: &[Member], player: Member) -> f64;
    /// Starting slots the roster cannot fill by position (one entry per opening).
    fn unfilled_slots(&self, roster: &[Member]) -> Vec<u8>;
}

/// Whether `after` leaves no starting slot unfillable that `before` could fill.
fn keeps_full_team(before: &[u8], after: &[u8]) -> bool {
    let count = |holes: &[u8], slot: u8| holes.iter().filter(|s| **s == slot).count();
    after
        .iter()
        .all(|&slot| count(after, slot) <= count(before, slot))
}

/// How much a swap lowers the opponent's best pickup: `add` leaves `pool` (threat per player)
/// and a drop of threat `released` joins it. Negative when the drop hands them more.
fn net_denial(pool: &[(Member, f64)], add: Member, released: f64) -> f64 {
    let best = |skip: Option<Member>| {
        pool.iter()
            .filter(|(m, _)| Some(*m) != skip)
            .map(|(_, t)| *t)
            .fold(0.0, f64::max)
    };
    best(None) - best(Some(add)).max(released)
}

/// Order two candidate results: better this week first, ties within [`WEEK_TIE`].
fn cmp_week(a: f64, b: f64) -> std::cmp::Ordering {
    if (a - b).abs() < WEEK_TIE {
        std::cmp::Ordering::Equal
    } else {
        a.total_cmp(&b)
    }
}

/// Build the claim list: up to `max_claims` claims, each worth at least `min_gain` this week
/// from the roster left by the claims above it, with up to `backups` fallback adds each.
///
/// A claim is worth what it raises your own objective plus what it denies your opponent:
/// a free agent on your roster is one they can't start against you.
///
/// Returns the claims, then up to [`MAX_BLOCKS`] blocks: swaps that follow the claims and do
/// nothing for your lineup but deny the opponent at least `min_gain`.
fn plan_claims(
    model: &impl ClaimModel,
    mut roster: Vec<Member>,
    mut open_spots: usize,
    min_gain: f64,
    max_claims: usize,
    backups: usize,
) -> (Vec<PlannedClaim>, Vec<PlannedClaim>) {
    let mut plan: Vec<PlannedClaim> = Vec::new();
    let mut blocks: Vec<PlannedClaim> = Vec::new();
    let mut blocking = false;
    let mut current = model.score(&roster);

    // Result of adding `add` and dropping `drop` from the current roster, if the swap is
    // allowed: it must keep a full team, must not cost season points (only the weeks after
    // this one for a player out this week; a large gain there for one on bye), and must help
    // this week: your own lineup for a claim, only the opponent's options for a block.
    let bye_gain = BYE_DROP_GAIN_PER_WEEK * model.future_weeks() as f64;
    let swap = |roster: &[Member],
                current: RosterScore,
                add: usize,
                drop: Option<Member>,
                denied: f64,
                blocking: bool| {
        let mut next: Vec<Member> = roster
            .iter()
            .copied()
            .filter(|m| Some(*m) != drop)
            .collect();
        next.push(Member::Free(add));
        if !keeps_full_team(&model.unfilled_slots(roster), &model.unfilled_slots(&next)) {
            return None;
        }
        let after = model.score(&next);
        let keeps_value = match drop.map_or(DropRule::Normal, |d| model.drop_rule(d)) {
            DropRule::Never => false,
            DropRule::Normal => after.season >= current.season - SEASON_TOLERANCE,
            DropRule::Out => after.future >= current.future - SEASON_TOLERANCE,
            DropRule::Bye => model.future_weeks() > 0 && after.future - current.future >= bye_gain,
        };
        let own = after.week - current.week;
        let helps = if blocking {
            own < min_gain && denied >= min_gain
        } else {
            own >= min_gain && own + denied >= min_gain
        };
        (keeps_value && helps).then_some((after, denied))
    };
    // A swap's worth this week, own gain and denial together (`current` is shared).
    let worth = |after: &RosterScore, denied: f64| after.week + denied;

    // Players cut by the claims above: back in the pool, where the opponent can claim them.
    let mut released: Vec<Member> = Vec::new();

    loop {
        blocking |= plan.len() >= max_claims;
        if blocking && blocks.len() >= MAX_BLOCKS {
            break;
        }
        let available: Vec<usize> = (0..model.free_agents())
            .filter(|a| !roster.contains(&Member::Free(*a)))
            .collect();
        let pool: Vec<(Member, f64)> = available
            .iter()
            .map(|&a| Member::Free(a))
            .chain(released.iter().copied())
            .map(|m| (m, model.threat(&roster, m)))
            .collect();
        let if_cut: HashMap<Member, f64> = roster
            .iter()
            .map(|&m| (m, model.threat(&roster, m)))
            .collect();
        let denial = |pool: &[(Member, f64)], add: usize, drop: Option<Member>| {
            net_denial(pool, Member::Free(add), drop.map_or(0.0, |d| if_cut[&d]))
        };
        let mut drops: Vec<Option<Member>> = roster
            .iter()
            .copied()
            .filter(|m| model.drop_rule(*m) != DropRule::Never)
            .map(Some)
            .collect();
        if open_spots > 0 {
            drops.push(None);
        }

        // Each free agent's best swap. Among drops that are equally good this week, prefer the
        // one that keeps the most season value, then the lowest-scoring player.
        let rank_drop = |d: &Option<Member>, after: &RosterScore, denied: f64| {
            let cut = d.map(|m| -model.value(m)).unwrap_or(f64::INFINITY);
            (worth(after, denied), after.season, cut)
        };
        let best = available
            .iter()
            .filter_map(|&add| {
                drops
                    .iter()
                    .filter_map(|&d| {
                        swap(&roster, current, add, d, denial(&pool, add, d), blocking)
                            .map(|(after, denied)| (add, d, after, denied))
                    })
                    .max_by(|x, y| {
                        let (wa, ssa, ca) = rank_drop(&x.1, &x.2, x.3);
                        let (wb, ssb, cb) = rank_drop(&y.1, &y.2, y.3);
                        cmp_week(wa, wb)
                            .then(ssa.total_cmp(&ssb))
                            .then(ca.total_cmp(&cb))
                    })
            })
            .max_by(|x, y| {
                cmp_week(worth(&x.2, x.3), worth(&y.2, y.3)).then(x.2.season.total_cmp(&y.2.season))
            });

        let Some((add, drop, after, denied)) = best else {
            if blocking {
                break;
            }
            blocking = true;
            continue;
        };

        // Backups: the next-best adds at the same position with the same drop, standing in for
        // `add` when it (and the backups above) are claimed first by higher-priority teams.
        // With `add` gone, what each keeps from the opponent is judged without him.
        let without_add: Vec<(Member, f64)> = pool
            .iter()
            .copied()
            .filter(|(m, _)| *m != Member::Free(add))
            .collect();
        let mut fallback: Vec<(usize, RosterScore, f64)> = available
            .iter()
            // A block has no backup: its add taken by anyone is still kept from the opponent.
            .filter(|&&b| !blocking && b != add && model.same_position(add, Member::Free(b)))
            .filter_map(|&b| {
                swap(
                    &roster,
                    current,
                    b,
                    drop,
                    denial(&without_add, b, drop),
                    false,
                )
                .map(|(after, denied)| (b, after, denied))
            })
            .collect();
        fallback.sort_by(|x, y| {
            cmp_week(worth(&y.1, y.2), worth(&x.1, x.2)).then(y.1.season.total_cmp(&x.1.season))
        });
        fallback.truncate(backups);

        let claims = if blocking { &mut blocks } else { &mut plan };
        claims.push(PlannedClaim {
            add,
            drop,
            before: current,
            after,
            denied,
            backups: fallback,
        });

        // Plan the next claim as if this one went through.
        match drop {
            Some(d) => {
                roster.retain(|m| *m != d);
                released.push(d);
            }
            None => open_spots -= 1,
        }
        roster.push(Member::Free(add));
        current = after;
    }
    (plan, blocks)
}

/// A player with a lineup candidate for each evaluated week (index 0 is this week).
struct Evaluated<'a> {
    player: &'a Player,
    weekly: Vec<LineupPlayer>,
    on_bye: bool,
}

impl Evaluated<'_> {
    fn total(&self) -> f64 {
        self.weekly.iter().map(|p| p.mean).sum()
    }
}

/// The real league: your roster, the free-agent shortlist, and this week's opponent.
struct League<'a> {
    mine: Vec<Evaluated<'a>>,
    free: Vec<Evaluated<'a>>,
    slots: &'a std::collections::BTreeMap<u8, u32>,
    /// Opponent's best lineup `(mean, variance)`; `None` without a matchup.
    opponent: Option<(f64, f64)>,
    /// Opponent's best lineup with each free agent added (same order as `free`); empty
    /// without a matchup.
    opponent_with: Vec<(f64, f64)>,
    /// The same for each of your players (same order as `mine`), should you cut him.
    opponent_with_mine: Vec<(f64, f64)>,
}

impl League<'_> {
    fn get(&self, m: Member) -> &Evaluated<'_> {
        match m {
            Member::Mine(i) => &self.mine[i],
            Member::Free(i) => &self.free[i],
        }
    }

    fn players(&self, roster: &[Member], week: usize) -> Vec<LineupPlayer> {
        roster
            .iter()
            .map(|m| self.get(*m).weekly[week].clone())
            .collect()
    }
}

impl ClaimModel for League<'_> {
    fn free_agents(&self) -> usize {
        self.free.len()
    }

    fn drop_rule(&self, m: Member) -> DropRule {
        let e = self.get(m);
        let now = &e.weekly[0];
        if now.locked {
            DropRule::Never
        } else if e.on_bye {
            DropRule::Bye
        } else if now
            .injury_status
            .as_deref()
            .is_some_and(|s| OUT_THIS_WEEK.contains(&s))
        {
            DropRule::Out
        } else {
            DropRule::Normal
        }
    }

    fn future_weeks(&self) -> usize {
        self.mine
            .first()
            .map_or(0, |e| e.weekly.len().saturating_sub(1))
    }

    fn value(&self, m: Member) -> f64 {
        self.get(m).total()
    }

    fn same_position(&self, add: usize, m: Member) -> bool {
        self.free[add].weekly[0].position == self.get(m).weekly[0].position
    }

    fn score(&self, roster: &[Member]) -> RosterScore {
        let week_players = |w: usize| self.players(roster, w);
        let now = week_players(0);
        let week = match self.opponent {
            Some((mean, var)) => best_win_probability(&now, self.slots, mean, var),
            None => max_projection_lineup(&now, self.slots).mean,
        };
        let this_week = max_projection_lineup(&now, self.slots).mean;
        let future: f64 = (1..=self.future_weeks())
            .map(|w| max_projection_lineup(&week_players(w), self.slots).mean)
            .sum();
        RosterScore {
            week,
            season: this_week + future,
            future,
        }
    }

    fn threat(&self, roster: &[Member], player: Member) -> f64 {
        let with = match player {
            Member::Mine(i) => self.opponent_with_mine.get(i),
            Member::Free(i) => self.opponent_with.get(i),
        };
        let (Some((mean, var)), Some(&(mean_with, var_with))) = (self.opponent, with) else {
            return 0.0;
        };
        // He can't be on both teams: judge your lineup without him.
        let now: Vec<LineupPlayer> = roster
            .iter()
            .filter(|m| **m != player)
            .map(|m| self.get(*m).weekly[0].clone())
            .collect();
        let as_is = best_win_probability(&now, self.slots, mean, var);
        let if_theirs = best_win_probability(&now, self.slots, mean_with, var_with);
        (as_is - if_theirs).max(0.0)
    }

    fn unfilled_slots(&self, roster: &[Member]) -> Vec<u8> {
        let positions: Vec<Position> = roster
            .iter()
            .map(|m| self.get(*m).weekly[0].position)
            .collect();
        unfilled_slots(self.slots, &positions)
    }
}

/// A player in a claim, as reported.
#[derive(Debug, Serialize)]
struct ClaimPlayer {
    player_id: i64,
    name: String,
    position: String,
    /// ESPN's projection this week.
    projection: f64,
    /// `"BYE"` or the injury designation, when there is one this week.
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<String>,
}

impl ClaimPlayer {
    fn new(e: &Evaluated) -> Self {
        let now = &e.weekly[0];
        Self {
            player_id: e.player.id,
            name: now.name.clone(),
            position: now.position.to_string(),
            projection: now.mean,
            status: if e.on_bye {
                Some("BYE".to_string())
            } else {
                now.injury_status.clone()
            },
        }
    }
}

/// The backup for a claim: same drop, different add.
#[derive(Debug, Serialize)]
struct Backup {
    add: ClaimPlayer,
    after: f64,
    /// This week's objective you would lose if your opponent got this add instead.
    denied: f64,
    season_change: f64,
}

/// One waiver claim to submit.
#[derive(Debug, Serialize)]
struct Claim {
    /// Priority order, starting at 1. Submit each claim followed by its backup.
    order: usize,
    add: ClaimPlayer,
    /// `None` when the roster has an open spot.
    drop: Option<ClaimPlayer>,
    /// This week's win probability (or projected points with no matchup) before and after.
    before: f64,
    after: f64,
    /// How much lower `before` would be if your opponent got this add instead: the value of
    /// keeping him from them, on top of `after - before`.
    denied: f64,
    /// Projected starting-lineup points gained through `through_week`.
    season_change: f64,
    /// Fallbacks in order; each assumes the adds above it were taken.
    backups: Vec<Backup>,
}

#[derive(Debug, Serialize)]
struct WaiverReport {
    season: u16,
    week: u16,
    through_week: u16,
    team: String,
    /// `None` when there is no matchup this week; claims are then ranked by projected points.
    opponent: Option<String>,
    /// Backups requested per claim.
    backups_requested: usize,
    claims: Vec<Claim>,
    /// Optional, after the claims and in order: each assumes the claims and the blocks above it.
    blocks: Vec<Block>,
}

/// A swap that does nothing for your lineup but takes a pickup from this week's opponent.
#[derive(Debug, Serialize)]
struct Block {
    add: ClaimPlayer,
    /// `None` when the roster has an open spot.
    drop: Option<ClaimPlayer>,
    /// Win probability kept by making the opponent settle for their next-best pickup.
    denied: f64,
}

/// Handle the waivers command.
pub async fn handle_waivers(params: WaiversParams) -> Result<()> {
    let ctx = MatchupContext::load(
        params.league_id,
        params.season,
        params.week,
        params.team.as_deref(),
        params.team_id,
        None,
        params.refresh,
    )
    .await?;

    let through = params
        .through_week
        .map(|w| w.as_u16())
        .unwrap_or(ctx.last_week)
        .max(ctx.week.as_u16());
    let weeks: Vec<Week> = (ctx.week.as_u16()..=through).map(Week::new).collect();

    if !params.as_json {
        println!("Loading player projections...");
    }
    let raw = get_player_data(PlayerDataRequest {
        debug: false,
        refresh: params.refresh,
        league_id: ctx.league_id,
        player_names: None,
        positions: None,
        season: ctx.season,
        week: ctx.week,
        injury_status_filter: None,
        roster_status_filter: None,
        fallback_slot_ids: Some(ctx.settings.rosterable_slot_ids()),
    })
    .await?;
    let pool: Vec<Player> = serde_json::from_value(raw)?;
    let by_id: HashMap<i64, &Player> = pool.iter().map(|p| (p.id, p)).collect();

    let evaluate = |player: &'_ Player| -> Option<(Vec<LineupPlayer>, bool)> {
        let weekly: Vec<LineupPlayer> = weeks
            .iter()
            .map(|&w| ctx.lineup_player(player, SLOT_BENCH, false, w))
            .collect::<Option<_>>()?;
        let on_bye = serde_json::to_value(player)
            .ok()
            .and_then(|v| infer_bye_week(&v, ctx.season.as_u16()))
            == Some(ctx.week.as_u16());
        Some((weekly, on_bye))
    };

    // My roster: IR-slot stashes stay put (dropping one frees no bench spot); everyone else,
    // injured or not, is a lineup option and a drop candidate.
    // This week's entries keep their real slot and lock, so locked players stay in place.
    let me = ctx.me();
    let this_week: HashMap<i64, LineupPlayer> = ctx
        .roster_players(me)
        .into_iter()
        .map(|p| (p.player_id, p))
        .collect();
    let mine: Vec<Evaluated> = this_week
        .keys()
        .filter_map(|id| {
            let player = by_id.get(id).copied()?;
            let (mut weekly, on_bye) = evaluate(player)?;
            weekly[0] = this_week[id].clone();
            Some(Evaluated {
                player,
                weekly,
                on_bye,
            })
        })
        .collect();

    // Roster spots excluding IR; an open one means a pickup needs no drop.
    let roster_spots: usize = ctx
        .settings
        .active_lineup_slots()
        .iter()
        .filter(|(slot, _)| **slot != SLOT_IR)
        .map(|(_, count)| *count as usize)
        .sum();
    let open_spots = roster_spots.saturating_sub(mine.len());

    // Free agents: healthy players on no roster, at a position this league starts.
    let rostered: HashSet<i64> = ctx
        .league
        .teams
        .iter()
        .flat_map(|t| t.roster.iter().flat_map(|r| &r.entries))
        .map(|e| e.player_id)
        .collect();
    let startable = ctx.settings.rosterable_positions();
    let mut free: Vec<Evaluated> = pool
        .iter()
        .filter(|p| !rostered.contains(&p.id))
        .filter_map(|player| {
            let position =
                Position::from_default_position_id(player.default_position_id as u8).ok()?;
            let wanted = match &params.positions {
                Some(filter) => filter.contains(&position),
                None => startable.contains(&position),
            };
            if !wanted {
                return None;
            }
            let (weekly, on_bye) = evaluate(player)?;
            Some(Evaluated {
                player,
                weekly,
                on_bye,
            })
        })
        // Any injury designation (questionable included) or a bye this week rules a free
        // agent out.
        .filter(|e| e.weekly[0].injury_status.is_none() && !e.on_bye && e.weekly[0].mean > 0.0)
        .collect();
    // Shortlist by this week's projection, then by the rest of the season.
    free.sort_by(|a, b| {
        b.weekly[0]
            .mean
            .total_cmp(&a.weekly[0].mean)
            .then(b.total().total_cmp(&a.total()))
    });
    let mut per_position: HashMap<Position, usize> = HashMap::new();
    free.retain(|e| {
        let n = per_position.entry(e.weekly[0].position).or_default();
        *n += 1;
        *n <= SHORTLIST_PER_POSITION
    });

    // The opponent's best lineup as is, and with each free agent added: a player you claim
    // is one they can't start against you.
    let opponent = ctx.opponent().ok();
    let best = |players: &[LineupPlayer]| {
        let lineup = max_projection_lineup(players, &ctx.slots);
        (lineup.mean, lineup.variance)
    };
    let opponent_lineup = opponent.map(|opp| best(&ctx.roster_players(opp)));
    let opponent_with_each = |players: &[Evaluated]| -> Vec<(f64, f64)> {
        let Some(opp) = opponent else {
            return Vec::new();
        };
        let theirs = ctx.roster_players(opp);
        players
            .iter()
            .map(|e| {
                let mut with = theirs.clone();
                // In their hands he is a fresh pickup, not locked into your slot.
                with.push(LineupPlayer {
                    current_slot: SLOT_BENCH,
                    locked: false,
                    ..e.weekly[0].clone()
                });
                best(&with)
            })
            .collect()
    };
    let opponent_with = opponent_with_each(&free);
    let opponent_with_mine = opponent_with_each(&mine);

    let league = League {
        mine,
        free,
        slots: &ctx.slots,
        opponent: opponent_lineup,
        opponent_with,
        opponent_with_mine,
    };
    let min_gain = if opponent_lineup.is_some() {
        0.001 // a tenth of a percentage point
    } else {
        0.1 // projected points
    };
    let (plan, planned_blocks) = plan_claims(
        &league,
        (0..league.mine.len()).map(Member::Mine).collect(),
        open_spots,
        min_gain,
        params.top,
        params.backups,
    );

    let claims = plan
        .iter()
        .enumerate()
        .map(|(i, c)| Claim {
            order: i + 1,
            add: ClaimPlayer::new(&league.free[c.add]),
            drop: c.drop.map(|d| ClaimPlayer::new(league.get(d))),
            before: c.before.week,
            after: c.after.week,
            denied: c.denied,
            season_change: c.after.season - c.before.season,
            backups: c
                .backups
                .iter()
                .map(|&(b, after, denied)| Backup {
                    add: ClaimPlayer::new(&league.free[b]),
                    after: after.week,
                    denied,
                    season_change: after.season - c.before.season,
                })
                .collect(),
        })
        .collect();

    let mut blocks: Vec<Block> = planned_blocks
        .iter()
        .map(|c| Block {
            add: ClaimPlayer::new(&league.free[c.add]),
            drop: c.drop.map(|d| ClaimPlayer::new(league.get(d))),
            denied: c.denied,
        })
        .collect();
    if blocks.iter().map(|b| b.denied).sum::<f64>() < MIN_BLOCK_TOTAL {
        blocks.clear();
    }

    let report = WaiverReport {
        season: ctx.season.as_u16(),
        week: ctx.week.as_u16(),
        through_week: through,
        team: me.display_name(),
        opponent: opponent.map(|o| o.display_name()),
        backups_requested: params.backups,
        claims,
        blocks,
    };

    if params.as_json {
        println!("{}", serde_json::to_string_pretty(&report)?); // tarpaulin::skip
    } else {
        print!("{}", report_text(&report)); // tarpaulin::skip
    }
    Ok(())
}

fn player_text(p: &ClaimPlayer) -> String {
    match &p.status {
        Some(status) => format!(
            "{} ({} {:.1}, {})",
            p.name, p.position, p.projection, status
        ),
        None => format!("{} ({} {:.1})", p.name, p.position, p.projection),
    }
}

/// The optional blocks section; empty when there are none.
fn blocks_text(r: &WaiverReport) -> String {
    let (Some(opp), false) = (&r.opponent, r.blocks.is_empty()) else {
        return String::new();
    };
    let total: f64 = r.blocks.iter().map(|b| b.denied).sum();
    let mut out = format!(
        "\nOptional blocks · worth {:+.1} to your win chance if {opp} would make these pickups\n\
         These do nothing for your lineup. Each takes the free agent who would most improve the\n\
         lineup {opp} can start against you, leaving them the next best, and costs you a\n\
         player who would not start for you through week {}. Submit them after the claims\n\
         above, in this order: each only counts once the ones above it go through.\n\n",
        total * 100.0,
        r.through_week
    );
    for b in &r.blocks {
        let drop = match &b.drop {
            Some(d) => format!("drop {}", player_text(d)),
            None => "use your open roster spot".to_string(),
        };
        out += &format!(
            "   Add {}, {}   {:+.1}\n",
            player_text(&b.add),
            drop,
            b.denied * 100.0
        );
    }
    out
}

/// Render the report as text.
fn report_text(r: &WaiverReport) -> String {
    let has_matchup = r.opponent.is_some();
    let fmt_score = |v: f64| {
        if has_matchup {
            format!("{:.1}%", v * 100.0)
        } else {
            format!("{v:.1} pts")
        }
    };
    let change = |before: f64, after: f64| {
        let delta = if has_matchup {
            (after - before) * 100.0
        } else {
            after - before
        };
        format!("{} → {} ({delta:+.1})", fmt_score(before), fmt_score(after))
    };
    // What keeping the add from your opponent is worth, when it is worth anything.
    let blocks = |denied: f64, indent: &str| match &r.opponent {
        Some(opp) if denied * 100.0 >= 0.05 => format!(
            "{indent}Also keeps him from {opp}: {:+.1} over their next-best pickup\n",
            denied * 100.0
        ),
        Some(opp) if denied * 100.0 <= -0.05 => format!(
            "{indent}The drop gives {opp} a better pickup: {:+.1}\n",
            denied * 100.0
        ),
        _ => String::new(),
    };

    let mut out = match &r.opponent {
        Some(opp) => format!("Waiver claims · week {} · {} vs {}\n", r.week, r.team, opp),
        None => format!(
            "Waiver claims · week {} · {} (no matchup: ranked by projected points)\n",
            r.week, r.team
        ),
    };
    let Some(first) = r.claims.first() else {
        out +=
            "\nNo healthy free agent improves your chances this week without costing you later.\n";
        out += &blocks_text(r);
        return out;
    };
    out += &format!(
        "{} with your best current lineup: {}\n\n",
        if has_matchup {
            "Win chance"
        } else {
            "Projected points"
        },
        fmt_score(first.before)
    );

    for c in &r.claims {
        let drop = c
            .drop
            .as_ref()
            .map(|d| format!("drop {}", player_text(d)))
            .unwrap_or_else(|| "use your open roster spot".to_string());
        out += &format!(
            "{}. Add {}, {}\n   {}   season {:+.1}\n",
            c.order,
            player_text(&c.add),
            drop,
            change(c.before, c.after),
            c.season_change
        );
        out += &blocks(c.denied, "   ");
        let drop_name = match &c.drop {
            Some(d) => format!("drop {}", d.name),
            None => "use your open roster spot".to_string(),
        };
        let mut taken = vec![c.add.name.clone()];
        for b in &c.backups {
            out += &format!(
                "   Backup if {} {} taken: add {}, {}\n      {}   season {:+.1}\n",
                taken.join(" and "),
                if taken.len() == 1 { "is" } else { "are" },
                player_text(&b.add),
                drop_name,
                change(c.before, b.after),
                b.season_change
            );
            out += &blocks(b.denied, "      ");
            taken.push(b.add.name.clone());
        }
        if c.backups.is_empty() && r.backups_requested > 0 {
            out += "   No backup: every other option either doesn't help this week or would cost projected\n   points later (often a bye week this drop would leave uncovered).\n";
        }
        out += "\n";
    }

    let optional = blocks_text(r);
    if !optional.is_empty() {
        out += optional.trim_start_matches('\n');
        out += "\n";
    }

    out += &format!(
        "Submit in this order: claim 1, its backups, claim 2, its backups, and so on. Backups drop\n\
         the same player as their claim, so ESPN cancels them once one goes through. Each claim\n\
         assumes the ones above it succeeded. Claims are ranked by what they add to your win\n\
         chance plus what they keep from your opponent (beyond their next-best pickup).\n\
         Season: projected starting-lineup points gained through week {}. Every claim keeps a\n\
         full team. Your whole roster outside the IR slot can be dropped: players out this week\n\
         are judged on later weeks only, and players on bye only for a big rest-of-season gain.\n\
         Injured (questionable included) and on-bye free agents are never suggested as adds.\n",
        r.through_week
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Toy model: each member has `(this week, season)` values and a position; a roster
    /// scores the sum of its best `starters` values in each, and its future as the best
    /// `starters` of season minus this week.
    #[derive(Default)]
    struct Toy {
        mine: Vec<(f64, f64, u8)>,
        free: Vec<(f64, f64, u8)>,
        starters: usize,
        undroppable: Vec<usize>,
        /// Out this week.
        out: Vec<usize>,
        /// On bye this week.
        bye: Vec<usize>,
        future_weeks: usize,
        /// What each free agent would cost you in the opponent's hands (missing: nothing).
        threat: Vec<f64>,
        /// The same for each of your players, should you cut him.
        mine_threat: Vec<f64>,
        /// Positions the lineup needs one of each; a missing one is an unfilled slot.
        required: Vec<u8>,
    }

    impl Toy {
        fn get(&self, m: Member) -> (f64, f64, u8) {
            match m {
                Member::Mine(i) => self.mine[i],
                Member::Free(i) => self.free[i],
            }
        }

        fn plan(&self, open: usize, top: usize) -> Vec<PlannedClaim> {
            self.plan_with_blocks(open, top).0
        }

        fn blocks(&self, open: usize, top: usize) -> Vec<PlannedClaim> {
            self.plan_with_blocks(open, top).1
        }

        fn plan_with_blocks(
            &self,
            open: usize,
            top: usize,
        ) -> (Vec<PlannedClaim>, Vec<PlannedClaim>) {
            plan_claims(
                self,
                (0..self.mine.len()).map(Member::Mine).collect(),
                open,
                0.1,
                top,
                2,
            )
        }
    }

    impl ClaimModel for Toy {
        fn free_agents(&self) -> usize {
            self.free.len()
        }
        fn drop_rule(&self, m: Member) -> DropRule {
            match m {
                Member::Mine(i) if self.undroppable.contains(&i) => DropRule::Never,
                Member::Mine(i) if self.bye.contains(&i) => DropRule::Bye,
                Member::Mine(i) if self.out.contains(&i) => DropRule::Out,
                _ => DropRule::Normal,
            }
        }
        fn future_weeks(&self) -> usize {
            self.future_weeks
        }
        fn value(&self, m: Member) -> f64 {
            self.get(m).1
        }
        fn same_position(&self, add: usize, m: Member) -> bool {
            self.free[add].2 == self.get(m).2
        }
        fn score(&self, roster: &[Member]) -> RosterScore {
            let top = |pick: &dyn Fn((f64, f64, u8)) -> f64| {
                let mut v: Vec<f64> = roster.iter().map(|m| pick(self.get(*m))).collect();
                v.sort_by(|a, b| b.total_cmp(a));
                v.iter().take(self.starters).sum::<f64>()
            };
            RosterScore {
                week: top(&|v| v.0),
                season: top(&|v| v.1),
                future: top(&|v| v.1 - v.0),
            }
        }
        fn threat(&self, _roster: &[Member], player: Member) -> f64 {
            let threat = match player {
                Member::Mine(i) => self.mine_threat.get(i),
                Member::Free(i) => self.threat.get(i),
            };
            threat.copied().unwrap_or(0.0)
        }
        fn unfilled_slots(&self, roster: &[Member]) -> Vec<u8> {
            self.required
                .iter()
                .copied()
                .filter(|pos| !roster.iter().any(|m| self.get(*m).2 == *pos))
                .collect()
        }
    }

    #[test]
    fn best_claim_first_with_a_backup_that_shares_its_drop() {
        // Two starters; member 2 never starts.
        let toy = Toy {
            mine: vec![(20.0, 60.0, 1), (5.0, 20.0, 2), (1.0, 1.0, 3)],
            // Free agent 2 does not beat the starter it would replace, so it is no backup.
            free: vec![
                (12.0, 12.0, 4),
                (10.0, 10.0, 4),
                (4.0, 4.0, 4),
                (8.0, 8.0, 4),
            ],
            starters: 2,
            undroppable: vec![],
            required: vec![],
            ..Toy::default()
        };
        let plan = toy.plan(0, 5);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].add, 0);
        assert_eq!(plan[0].drop, Some(Member::Mine(2)));
        // If free agent 0 is taken, take free agent 1 with the same drop.
        let backups: Vec<usize> = plan[0].backups.iter().map(|b| b.0).collect();
        assert_eq!(backups, vec![1, 3]);
    }

    #[test]
    fn cuts_the_lowest_scorer_when_this_week_is_equal() {
        // One starter. A starting kicker (pos 9) and a lower-scoring bench WR (pos 3);
        // either drop gives the same week and season.
        let toy = Toy {
            mine: vec![(8.0, 8.0, 9), (1.0, 2.0, 3)],
            free: vec![(10.0, 10.0, 9)],
            starters: 1,
            undroppable: vec![],
            required: vec![],
            ..Toy::default()
        };
        let plan = toy.plan(0, 5);
        assert_eq!(plan[0].drop, Some(Member::Mine(1)));
    }

    #[test]
    fn never_trades_season_value_for_a_one_week_bump() {
        // Member 1 scores nothing this week but is a season starter.
        let toy = Toy {
            mine: vec![(20.0, 60.0, 1), (0.0, 50.0, 2)],
            free: vec![(15.0, 15.0, 3)],
            starters: 2,
            undroppable: vec![],
            required: vec![],
            ..Toy::default()
        };
        assert!(toy.plan(0, 5).is_empty());
        // With an open spot the add costs nothing, so it is recommended.
        let plan = toy.plan(1, 5);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].drop, None);
    }

    #[test]
    fn undroppable_players_are_never_cut() {
        let toy = Toy {
            mine: vec![(5.0, 5.0, 1), (0.0, 0.0, 1)],
            free: vec![(10.0, 10.0, 1)],
            starters: 1,
            undroppable: vec![1],
            required: vec![],
            ..Toy::default()
        };
        let plan = toy.plan(0, 5);
        assert_eq!(plan[0].drop, Some(Member::Mine(0)));
    }

    #[test]
    fn later_claims_assume_earlier_ones_succeeded() {
        let toy = Toy {
            mine: vec![(2.0, 2.0, 1), (1.0, 1.0, 2)],
            free: vec![(10.0, 10.0, 1), (9.0, 9.0, 2)],
            starters: 2,
            undroppable: vec![],
            required: vec![],
            ..Toy::default()
        };
        let plan = toy.plan(0, 5);
        assert_eq!(plan.len(), 2);
        assert_ne!(plan[0].drop, plan[1].drop);
        assert_eq!(plan[1].before, plan[0].after);
        assert_eq!(toy.plan(0, 1).len(), 1);
    }

    #[test]
    fn never_drops_the_only_player_at_a_required_position() {
        // A kicker (pos 9) is required. He is the weakest player, but dropping him for a
        // better WR (pos 3) would leave the kicker slot empty.
        let toy = Toy {
            mine: vec![(10.0, 10.0, 3), (2.0, 2.0, 9)],
            free: vec![(12.0, 12.0, 3)],
            starters: 1,
            undroppable: vec![],
            required: vec![3, 9],
            ..Toy::default()
        };
        let plan = toy.plan(0, 5);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].drop, Some(Member::Mine(0)));
    }

    #[test]
    fn filling_an_existing_hole_is_allowed() {
        // No kicker on the roster yet: adding one may drop anyone.
        let toy = Toy {
            mine: vec![(10.0, 10.0, 3), (1.0, 1.0, 3)],
            free: vec![(8.0, 8.0, 9)],
            starters: 2,
            undroppable: vec![],
            required: vec![3, 9],
            ..Toy::default()
        };
        let plan = toy.plan(0, 5);
        assert_eq!(plan[0].drop, Some(Member::Mine(1)));
    }

    #[test]
    fn keeps_full_team_compares_holes_per_slot() {
        assert!(keeps_full_team(&[], &[]));
        assert!(keeps_full_team(&[17], &[]));
        assert!(!keeps_full_team(&[], &[17]));
        // Trading one hole for a different one is not allowed either.
        assert!(!keeps_full_team(&[0], &[17]));
        assert!(keeps_full_team(&[2, 2], &[2]));
    }

    #[test]
    fn backups_stand_in_for_the_same_position() {
        // Free agent 1 (another position) helps with the same drop but is no substitute.
        let toy = Toy {
            mine: vec![(20.0, 20.0, 1), (1.0, 1.0, 2)],
            free: vec![(12.0, 12.0, 4), (11.0, 11.0, 5), (9.0, 9.0, 4)],
            starters: 2,
            undroppable: vec![],
            required: vec![],
            ..Toy::default()
        };
        let plan = toy.plan(0, 1);
        let backups: Vec<usize> = plan[0].backups.iter().map(|b| b.0).collect();
        assert_eq!(backups, vec![2]);
    }

    #[test]
    fn an_injured_bench_player_goes_before_a_healthy_one() {
        // Two starters. Member 2 is out this week with little left after it; member 3 is a
        // healthy bench player who starts later in the season.
        let toy = Toy {
            mine: vec![
                (20.0, 60.0, 1),
                (10.0, 30.0, 2),
                (0.0, 4.0, 3),
                (5.0, 25.0, 3),
            ],
            free: vec![(12.0, 24.0, 3)],
            starters: 2,
            out: vec![2],
            future_weeks: 2,
            ..Toy::default()
        };
        let plan = toy.plan(0, 5);
        assert_eq!(plan[0].drop, Some(Member::Mine(2)));
    }

    #[test]
    fn an_injured_player_is_judged_on_later_weeks_only() {
        // Member 1 is out this week but a starter after it: no swap may cut him.
        let toy = Toy {
            mine: vec![(20.0, 60.0, 1), (0.0, 40.0, 2)],
            free: vec![(15.0, 30.0, 3)],
            starters: 2,
            out: vec![1],
            future_weeks: 2,
            ..Toy::default()
        };
        assert!(toy.plan(0, 5).is_empty());
        // Out for good: his later weeks are worth less than the pickup's, so he can go.
        let toy = Toy {
            mine: vec![(20.0, 60.0, 1), (0.0, 1.0, 2)],
            ..toy
        };
        assert_eq!(toy.plan(0, 5)[0].drop, Some(Member::Mine(1)));
    }

    #[test]
    fn a_player_on_bye_needs_a_big_future_gain() {
        // Member 1 is on bye: any pickup looks better this week. A small future upgrade is
        // not enough (two later weeks need 6 points); a big one is.
        let small = Toy {
            mine: vec![(20.0, 60.0, 1), (0.0, 30.0, 2)],
            free: vec![(15.0, 49.0, 3)],
            starters: 2,
            bye: vec![1],
            future_weeks: 2,
            ..Toy::default()
        };
        assert!(small.plan(0, 5).is_empty());
        let big = Toy {
            free: vec![(15.0, 51.0, 3)],
            ..small
        };
        assert_eq!(big.plan(0, 5)[0].drop, Some(Member::Mine(1)));
        // With no weeks left after this one, a bye is never cut.
        let last = Toy {
            future_weeks: 0,
            ..big
        };
        assert!(last.plan(0, 5).is_empty());
    }

    #[test]
    fn keeping_a_player_from_the_opponent_counts() {
        // One starter. Free agent 0 helps you more; free agent 1 helps a little but would
        // help your opponent a lot, so he is worth more overall.
        let toy = Toy {
            mine: vec![(10.0, 10.0, 1), (0.0, 0.0, 2), (0.0, 0.0, 2)],
            free: vec![(13.0, 13.0, 1), (11.0, 11.0, 1)],
            starters: 1,
            threat: vec![0.0, 5.0],
            ..Toy::default()
        };
        let plan = toy.plan(0, 5);
        assert_eq!(plan[0].add, 1);
        assert_eq!(plan[0].denied, 5.0);
    }

    #[test]
    fn blocking_counts_only_the_gap_to_the_opponents_next_option() {
        let pool = |threats: &[f64]| -> Vec<(Member, f64)> {
            threats
                .iter()
                .enumerate()
                .map(|(i, t)| (Member::Free(i), *t))
                .collect()
        };
        let p = pool(&[5.0, 4.0, 1.0]);
        let d = |i: usize| net_denial(&p, Member::Free(i), 0.0);
        assert_eq!((d(0), d(1), d(2)), (1.0, 0.0, 0.0));
        // Equal options: blocking one blocks nothing.
        let p = pool(&[3.0, 3.0]);
        assert_eq!(net_denial(&p, Member::Free(0), 0.0), 0.0);
        // A lone option is worth all of it; a harmless one nothing.
        let p = pool(&[2.0, -1.0]);
        assert_eq!(net_denial(&p, Member::Free(0), 0.0), 2.0);
        assert_eq!(net_denial(&p, Member::Free(1), 0.0), 0.0);
    }

    #[test]
    fn a_drop_the_opponent_would_pick_up_counts_against_the_swap() {
        let pool = vec![(Member::Free(0), 5.0), (Member::Free(1), 4.0)];
        // Blocking their best pickup while cutting a better one for them is a net loss.
        assert_eq!(net_denial(&pool, Member::Free(0), 7.0), -2.0);
        // A cut worth less to them than what is already available changes nothing.
        assert_eq!(net_denial(&pool, Member::Free(1), 3.0), 0.0);
    }

    #[test]
    fn cuts_the_player_the_opponent_cannot_use() {
        // Two starters. Members 1 and 2 never start for you, but member 1 would for them.
        let toy = Toy {
            mine: vec![(10.0, 10.0, 1), (0.0, 0.0, 2), (0.0, 0.0, 3)],
            free: vec![(13.0, 13.0, 1)],
            starters: 2,
            mine_threat: vec![0.0, 6.0, 0.0],
            ..Toy::default()
        };
        let plan = toy.plan(0, 5);
        assert_eq!(plan[0].drop, Some(Member::Mine(2)));
    }

    #[test]
    fn a_blocked_player_is_not_cut_to_block_the_next_one() {
        // Neither free agent starts for you; both would for your opponent. One spare to cut.
        let toy = Toy {
            mine: vec![(10.0, 10.0, 1), (0.0, 0.0, 2)],
            free: vec![(5.0, 5.0, 3), (4.0, 4.0, 3)],
            starters: 1,
            threat: vec![3.0, 2.0],
            ..Toy::default()
        };
        let blocks = toy.blocks(0, 5);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].add, 0);
    }

    #[test]
    fn blocks_follow_the_claims_and_stop_at_the_limit() {
        // One starter and plenty of spares. Free agent 0 helps you; the rest only block.
        let toy = Toy {
            mine: vec![(10.0, 10.0, 1); 1]
                .into_iter()
                .chain(vec![(0.0, 0.0, 2); 6])
                .collect(),
            free: vec![
                (13.0, 13.0, 1),
                (5.0, 5.0, 3),
                (4.0, 4.0, 3),
                (3.0, 3.0, 3),
                (2.0, 2.0, 3),
                (1.0, 1.0, 3),
            ],
            starters: 1,
            threat: vec![0.0, 9.0, 7.0, 5.0, 3.0, 1.0],
            ..Toy::default()
        };
        let (plan, blocks) = toy.plan_with_blocks(0, 5);
        assert_eq!(plan.iter().map(|c| c.add).collect::<Vec<_>>(), vec![0]);
        let adds: Vec<usize> = blocks.iter().map(|c| c.add).collect();
        assert_eq!(adds, vec![1, 2, 3]);
        assert_eq!(blocks[0].before, plan[0].after);
        assert!(blocks.iter().all(|b| b.backups.is_empty()));
    }

    #[test]
    fn a_block_is_listed_when_the_drop_costs_nothing() {
        // The free agent never starts for you, but would for your opponent.
        let toy = Toy {
            mine: vec![(10.0, 10.0, 1), (0.0, 0.0, 2)],
            free: vec![(5.0, 5.0, 3)],
            starters: 1,
            threat: vec![2.0],
            ..Toy::default()
        };
        assert!(toy.plan(0, 5).is_empty());
        let blocks = toy.blocks(0, 5);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].drop, Some(Member::Mine(1)));
        assert_eq!(blocks[0].after.week, blocks[0].before.week);
        // Not at the cost of a player you need later.
        let toy = Toy {
            mine: vec![(10.0, 10.0, 1), (0.0, 30.0, 2)],
            starters: 2,
            ..toy
        };
        assert!(toy.blocks(0, 5).is_empty());
    }
}
