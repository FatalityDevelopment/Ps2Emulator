//! Drive mechanics timing: spin-up, seeks, rotational latency and sector
//! reads, in EE cycles.
//!
//! The model and its constants follow PCSX2 (`CDVD_internal.h`,
//! `cdvdStartSeek`), which were tuned against games: CLV discs read at a
//! constant rate capped at 10.3× (CD) / 1.6× (DVD); CAV discs spin at a
//! constant rate, so the read rate grows from 40% at the centre to 100% at
//! the edge. Seeks within a few sectors are absorbed by reading ahead;
//! longer ones are "fast" or "full" seeks of fixed duration. Positions
//! passed in are radial: on a dual-layer disc, layer 1 sectors count from
//! the layer's start (both layers run from the centre outwards).

use crate::rtc::EE_CLOCK_HZ;

/// Spin-up from rest (333 ms).
pub(crate) const SPIN_UP: u64 = EE_CLOCK_HZ / 3;
/// Spinning down for `Stop` (166 ms).
pub(crate) const SPIN_DOWN: u64 = EE_CLOCK_HZ / 6;
/// Full seek (100 ms).
const FULL_SEEK: u64 = EE_CLOCK_HZ / 10;
/// Fast seek (30 ms).
const FAST_SEEK: u64 = EE_CLOCK_HZ * 3 / 100;

/// `SpindleCtrl` bits (N-command read parameter 9).
const SPINDLE_SPEED: u8 = 0x07;
const SPINDLE_CAV: u8 = 0x80;

/// Disc medium, which sets the data rate and geometry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Medium {
    Cd,
    Dvd,
}

impl Medium {
    /// Sectors per second at 1×.
    fn sectors_per_second(self) -> f64 {
        match self {
            Self::Cd => 75.0,
            Self::Dvd => 675.0,
        }
    }

    /// Outer-edge rotations per minute at 1×.
    fn max_rpm(self) -> f64 {
        match self {
            Self::Cd => 497.0,
            Self::Dvd => 1515.0,
        }
    }

    /// Highest effective CLV multiplier.
    fn clv_cap(self) -> f64 {
        match self {
            Self::Cd => 10.3,
            Self::Dvd => 1.6,
        }
    }

    /// Nominal disc size used to place a sector between centre and edge.
    fn nominal_sectors(self) -> f64 {
        match self {
            Self::Cd => 360_000.0,
            Self::Dvd => 2_298_496.0,
        }
    }

    /// Seeks shorter than this are absorbed by reading ahead.
    fn contiguous_delta(self) -> u32 {
        match self {
            Self::Cd => 8,
            Self::Dvd => 16,
        }
    }

    /// Seeks shorter than this are fast seeks.
    fn fast_seek_delta(self) -> u32 {
        match self {
            Self::Cd => 4371,
            Self::Dvd => 14764,
        }
    }

    /// Radial position of `sector`: 0 at the centre, 1 at the nominal edge.
    fn position(self, sector: u32) -> f64 {
        f64::from(sector) / self.nominal_sectors()
    }
}

/// Spindle setting chosen by the last read command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Spindle {
    /// Speed multiplier (1, 2, 4, 12 or 24).
    speed: u32,
    /// Constant angular velocity (otherwise constant linear velocity).
    cav: bool,
}

ps2_state::fields!(Spindle { speed, cav });

impl Default for Spindle {
    /// The power-on setting: 4×, CLV.
    fn default() -> Self {
        Self { speed: 4, cav: false }
    }
}

impl Spindle {
    /// Decodes read parameter 9. A zero speed field selects the medium's
    /// maximum; `None` for speeds the medium cannot do (12×/24× on DVD).
    pub(crate) fn from_param(param: u8, medium: Medium) -> Option<Self> {
        let field = match param & 0x3f {
            0 if medium == Medium::Dvd => 3,
            0 => 5,
            _ => param & SPINDLE_SPEED,
        };
        let speed = match (field, medium) {
            (1, _) => 1,
            (2, _) => 2,
            (3, _) => 4,
            (4, Medium::Cd) => 12,
            (5, Medium::Cd) => 24,
            _ => return None,
        };
        Some(Self { speed, cav: param & SPINDLE_CAV != 0 })
    }

    /// Time to read one sector at `sector`.
    pub(crate) fn sector_time(self, medium: Medium, sector: u32) -> u64 {
        let rate = if self.cav {
            f64::from(self.speed) * (0.4 + 0.6 * medium.position(sector))
        } else {
            f64::from(self.speed).min(medium.clv_cap())
        };
        cycles(1.0 / (medium.sectors_per_second() * rate))
    }

    /// Time for one disc revolution at `sector`.
    pub(crate) fn rotation_time(self, medium: Medium, sector: u32) -> u64 {
        let rpm = if self.cav {
            medium.max_rpm() * f64::from(self.speed)
        } else {
            // CLV spins fastest at the centre.
            let slowdown = 1.4 - 0.6 * medium.position(sector);
            medium.max_rpm() * f64::from(self.speed).min(medium.clv_cap()) * slowdown
        };
        cycles(60.0 / rpm)
    }

    /// Time from issuing a command until the head is over the target,
    /// `delta` sectors from its position and at radial position `to`; a
    /// read adds the first sector's read time. Spins the disc up first if
    /// it is at rest.
    pub(crate) fn access_time(
        self,
        medium: Medium,
        delta: u32,
        to: u32,
        spinning: bool,
        read: bool,
    ) -> u64 {
        let seek = if !spinning {
            Some(SPIN_UP)
        } else if delta >= medium.fast_seek_delta() {
            Some(FULL_SEEK)
        } else if delta >= medium.contiguous_delta() {
            Some(FAST_SEEK)
        } else {
            None
        };
        let first_sector = if read { self.sector_time(medium, to) } else { 0 };
        match seek {
            Some(seek) => seek + first_sector,
            // Reading on: wait half a revolution on average for the target,
            // unless the head is already there.
            None if delta > 0 || !read => self.rotation_time(medium, to) / 2 + first_sector,
            None => first_sector,
        }
    }
}

/// Seconds to EE cycles (at least one).
fn cycles(seconds: f64) -> u64 {
    ((seconds * EE_CLOCK_HZ as f64) as u64).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = EE_CLOCK_HZ / 1000;

    #[test]
    fn spindle_parameter_decodes_speed_and_mode() {
        let max_dvd = Spindle::from_param(0x80, Medium::Dvd).unwrap();
        assert_eq!(max_dvd, Spindle { speed: 4, cav: true });
        assert_eq!(Spindle::from_param(0, Medium::Cd).unwrap().speed, 24);
        assert_eq!(Spindle::from_param(4, Medium::Cd).unwrap().speed, 12);
        assert_eq!(Spindle::from_param(4, Medium::Dvd), None);
        assert_eq!(Spindle::from_param(6, Medium::Cd), None);
    }

    #[test]
    fn clv_reads_at_a_capped_constant_rate() {
        let dvd = Spindle::from_param(0, Medium::Dvd).unwrap();
        // 675 sectors/s × 1.6 ≈ 0.926 ms per sector anywhere on the disc.
        let time = dvd.sector_time(Medium::Dvd, 0);
        assert_eq!(time, dvd.sector_time(Medium::Dvd, 2_000_000));
        assert_eq!(time, EE_CLOCK_HZ / 1080);
    }

    #[test]
    fn cav_reads_faster_towards_the_edge() {
        let cd = Spindle::from_param(0x85, Medium::Cd).unwrap();
        let centre = cd.sector_time(Medium::Cd, 0);
        let edge = cd.sector_time(Medium::Cd, 360_000);
        assert_eq!(centre, cycles(1.0 / (75.0 * (24.0 * 0.4))));
        assert_eq!(edge, cycles(1.0 / (75.0 * 24.0)));
    }

    #[test]
    fn access_time_picks_spin_up_seek_or_read_ahead() {
        let dvd = Spindle::from_param(0, Medium::Dvd).unwrap();
        let sector = dvd.sector_time(Medium::Dvd, 100_000);
        let access = |from: u32, spinning, read| {
            dvd.access_time(Medium::Dvd, from.abs_diff(100_000), 100_000, spinning, read)
        };
        assert_eq!(access(100_000, false, true), SPIN_UP + sector);
        assert_eq!(access(0, true, true), FULL_SEEK + sector);
        assert_eq!(access(99_000, true, true), FAST_SEEK + sector);
        assert_eq!(access(100_000, true, true), sector, "head already there");
        let half_turn = dvd.rotation_time(Medium::Dvd, 100_000) / 2;
        assert_eq!(access(99_995, true, true), half_turn + sector);
        assert_eq!(access(100_000, true, false), half_turn, "seek command");
        assert!((15 * MS..30 * MS).contains(&(2 * half_turn)), "DVD CLV revolution");
    }
}
