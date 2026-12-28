//! Pure-SI building envelope retrofit patches and their composition algebra.
//!
//! [`EnvelopePatch`] is the canonical overlay a caller applies to a live
//! dwelling's envelope: every field is optional, every unit is pure SI
//! (m2 K/W, W/(m2 K), m, dimensionless transmittance, 1/h ACH50), and the
//! whole struct uses plain derived serde with no field-level default or skip
//! attributes, so it round-trips through postcard and any other codec without
//! schema evolution hooks. [`WindowOverhangPatch`] is the overhang target of
//! [`EnvelopePatch::window_overhang`].
//!
//! Patches compose deterministically: relative R additions accumulate
//! additively, the wall R multiplier accumulates multiplicatively, and every
//! absolute target (window U-factor and SHGC, door U-factor or R-value,
//! exterior shading, ACH50) resolves to the last patch that set it. The
//! overhang target merges field-wise: `depth_m` and `top_offset_m` are
//! last-effective-wins, while `height_m` carries the earlier patch's value
//! when the later patch leaves it `None`, including across a clearing overhang
//! target. Composing a later door U-factor over an earlier door R-value (or
//! vice versa) clears the superseded representation so the mutual exclusion
//! holds after any number of compositions.

use serde::{Deserialize, Serialize};

use crate::HaresError;

/// An exterior window overhang retrofit target.
///
/// `depth_m == 0.0` is meaningful: it clears an existing overhang, so a patch
/// carrying `Some(WindowOverhangPatch::default())` is an effective patch, not
/// a no-op. Composition merges the target field-wise: `depth_m` and
/// `top_offset_m` resolve to the later patch, while `height_m` carries the
/// earlier override when the later patch omits it, including across a clear.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WindowOverhangPatch {
    /// Overhang projection depth outward from the window plane `[m]`; `0.0`
    /// clears an existing overhang.
    pub depth_m: f64,
    /// Vertical distance from the window top edge down to the overhang's
    /// underside at the wall `[m]`; `0.0` places the overhang at the top edge.
    pub top_offset_m: f64,
    /// Overhang height along the wall, when the installation constrains it
    /// `[m]`; `None` lets the geometry derive it in a single patch, and in a
    /// composition carries the earlier patch's override unchanged.
    pub height_m: Option<f64>,
}

impl WindowOverhangPatch {
    /// Validates the overhang geometry fail-closed.
    ///
    /// # Errors
    ///
    /// [`HaresError::Envelope`] naming the offending field and value for a
    /// negative or non-finite `depth_m` or `top_offset_m`, or a `height_m`
    /// that is set but not strictly positive and finite.
    pub fn validate(&self) -> Result<(), HaresError> {
        for (name, value) in [
            ("depth_m", self.depth_m),
            ("top_offset_m", self.top_offset_m),
        ] {
            if !value.is_finite() || value < 0.0 {
                return Err(HaresError::Envelope(format!(
                    "envelope patch window_overhang.{name} must be finite and >= 0.0, got {value}"
                )));
            }
        }
        if let Some(height) = self.height_m
            && (!height.is_finite() || height <= 0.0)
        {
            return Err(HaresError::Envelope(format!(
                "envelope patch window_overhang.height_m must be finite and > 0.0 when set, \
                 got {height}"
            )));
        }
        Ok(())
    }
}

/// A canonical, pure-SI envelope retrofit overlay.
///
/// Every field is optional and independent; a patch with every field unset is
/// rejected. Relative fields accumulate across compositions
/// (`attic_r_add_m2_k_w` and `floor_r_add_m2_k_w` additively,
/// `wall_r_mult` multiplicatively); every other field is an absolute target
/// resolved to the last patch that set it. The door U-factor and door
/// R-value are mutually exclusive representations of the same retrofit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EnvelopePatch {
    /// Added attic/floor assembly R-value for conditioned attic-edge floors
    /// and conditioned roofs facing outdoors `[m2 K/W]`; accumulates
    /// additively.
    pub attic_r_add_m2_k_w: Option<f64>,
    /// Multiplier on above-grade conditioned wall and rim-joist effective
    /// R-value `[dimensionless]`; accumulates multiplicatively.
    pub wall_r_mult: Option<f64>,
    /// Added floor/slab assembly R-value for conditioned floor edges
    /// `[m2 K/W]`; accumulates additively.
    pub floor_r_add_m2_k_w: Option<f64>,
    /// Absolute window U-factor (excluding skylights) `[W/(m2 K)]`.
    pub window_u_w_m2_k: Option<f64>,
    /// Absolute window solar heat gain coefficient `[dimensionless]` in
    /// `(0.0, 1.0]`.
    pub window_shgc: Option<f64>,
    /// Absolute door U-factor `[W/(m2 K)]`; mutually exclusive with
    /// `door_r_m2_k_w`.
    pub door_u_w_m2_k: Option<f64>,
    /// Absolute door assembly R-value `[m2 K/W]`; mutually exclusive with
    /// `door_u_w_m2_k`.
    pub door_r_m2_k_w: Option<f64>,
    /// Absolute exterior summer shading direct transmittance
    /// `[dimensionless]` in `[0.0, 1.0]`.
    pub window_exterior_shading_summer: Option<f64>,
    /// Absolute exterior winter shading direct transmittance
    /// `[dimensionless]` in `[0.0, 1.0]`.
    pub window_exterior_shading_winter: Option<f64>,
    /// Exterior overhang install, replace, or clear target; `Some` with
    /// `depth_m == 0.0` clears an existing overhang.
    pub window_overhang: Option<WindowOverhangPatch>,
    /// Absolute blower-door airtightness at 50 Pa `[1/h]`.
    pub ach50_new: Option<f64>,
}

impl EnvelopePatch {
    /// True when the patch changes nothing: every field it sets is at its
    /// neutral value (`attic_r_add_m2_k_w == 0.0`,
    /// `floor_r_add_m2_k_w == 0.0`, `wall_r_mult == 1.0`) and no absolute
    /// target is set. Callers short-circuit on this without recording or
    /// rebuilding. An entirely unset patch is vacuously neutral here but is
    /// still rejected by [`EnvelopePatch::validate`].
    #[must_use]
    pub fn is_no_op(&self) -> bool {
        self.attic_r_add_m2_k_w.is_none_or(|value| value == 0.0)
            && self.floor_r_add_m2_k_w.is_none_or(|value| value == 0.0)
            && self.wall_r_mult.is_none_or(|value| value == 1.0)
            && self.window_u_w_m2_k.is_none()
            && self.window_shgc.is_none()
            && self.door_u_w_m2_k.is_none()
            && self.door_r_m2_k_w.is_none()
            && self.window_exterior_shading_summer.is_none()
            && self.window_exterior_shading_winter.is_none()
            && self.window_overhang.is_none()
            && self.ach50_new.is_none()
    }

    /// Validates every supplied field fail-closed before anything mutates.
    ///
    /// # Errors
    ///
    /// [`HaresError::Envelope`] for an empty patch, a non-finite value, an
    /// out-of-domain value, or `door_u_w_m2_k` and `door_r_m2_k_w` both set.
    /// Each message names the offending field and value.
    pub fn validate(&self) -> Result<(), HaresError> {
        if *self == Self::default() {
            return Err(HaresError::Envelope(
                "envelope patch must set at least one of attic_r_add_m2_k_w, wall_r_mult, \
                 floor_r_add_m2_k_w, window_u_w_m2_k, window_shgc, door_u_w_m2_k, \
                 door_r_m2_k_w, window_exterior_shading_summer, \
                 window_exterior_shading_winter, window_overhang, or ach50_new"
                    .to_string(),
            ));
        }
        if self.door_u_w_m2_k.is_some() && self.door_r_m2_k_w.is_some() {
            return Err(HaresError::Envelope(format!(
                "envelope patch door_u_w_m2_k and door_r_m2_k_w are mutually exclusive \
                 representations of one door retrofit; set exactly one, got \
                 door_u_w_m2_k = {:?} and door_r_m2_k_w = {:?}",
                self.door_u_w_m2_k, self.door_r_m2_k_w
            )));
        }
        const GE_ZERO: fn(f64) -> bool = |value| value >= 0.0;
        const GT_ZERO: fn(f64) -> bool = |value| value > 0.0;
        for (name, value, requirement, acceptable) in [
            (
                "attic_r_add_m2_k_w",
                self.attic_r_add_m2_k_w,
                ">= 0.0",
                GE_ZERO,
            ),
            ("wall_r_mult", self.wall_r_mult, "> 0.0", GT_ZERO),
            (
                "floor_r_add_m2_k_w",
                self.floor_r_add_m2_k_w,
                ">= 0.0",
                GE_ZERO,
            ),
            ("window_u_w_m2_k", self.window_u_w_m2_k, "> 0.0", GT_ZERO),
            (
                "window_shgc",
                self.window_shgc,
                "in (0.0, 1.0]",
                (|value: f64| value > 0.0 && value <= 1.0) as fn(f64) -> bool,
            ),
            ("door_u_w_m2_k", self.door_u_w_m2_k, "> 0.0", GT_ZERO),
            ("door_r_m2_k_w", self.door_r_m2_k_w, "> 0.0", GT_ZERO),
            ("ach50_new", self.ach50_new, "> 0.0", GT_ZERO),
        ] {
            if let Some(value) = value
                && (!value.is_finite() || !acceptable(value))
            {
                return Err(HaresError::Envelope(format!(
                    "envelope patch {name} must be finite and {requirement}, got {value}"
                )));
            }
        }
        for (name, value) in [
            (
                "window_exterior_shading_summer",
                self.window_exterior_shading_summer,
            ),
            (
                "window_exterior_shading_winter",
                self.window_exterior_shading_winter,
            ),
        ] {
            if let Some(value) = value
                && (!value.is_finite() || !(0.0..=1.0).contains(&value))
            {
                return Err(HaresError::Envelope(format!(
                    "envelope patch {name} must be finite and in [0.0, 1.0], got {value}"
                )));
            }
        }
        if let Some(overhang) = &self.window_overhang {
            overhang.validate()?;
        }
        Ok(())
    }

    /// Composes `later` onto `self`, the accumulated effective patch, and
    /// validates the result.
    ///
    /// Relative R additions accumulate additively, `wall_r_mult` accumulates
    /// multiplicatively, and absolute targets take `later`'s value when set,
    /// keeping `self`'s otherwise. The overhang target merges field-wise:
    /// `depth_m` and `top_offset_m` take `later`'s values while `height_m`
    /// keeps `self`'s override when `later` omits it, including across a
    /// clear. A later door U-factor clears an earlier door R-value and vice
    /// versa, so the mutual exclusion holds after any composition chain. A
    /// neutral `later` patch returns `self` unchanged.
    /// `later` must be valid; `self` is expected to be valid (any composition
    /// output, or a patch that passed [`EnvelopePatch::validate`]).
    ///
    /// # Errors
    ///
    /// [`HaresError::Envelope`] from validating `later` or the composed
    /// result, including additive or multiplicative accumulation that
    /// overflows to a non-finite value or, for the multiplier, underflows to
    /// zero.
    pub fn compose(&self, later: &Self) -> Result<Self, HaresError> {
        later.validate()?;
        if later.is_no_op() {
            self.validate()?;
            return Ok(*self);
        }
        let attic_r_add_m2_k_w = checked_add_field(
            self.attic_r_add_m2_k_w,
            later.attic_r_add_m2_k_w,
            "attic_r_add_m2_k_w",
        )?;
        let floor_r_add_m2_k_w = checked_add_field(
            self.floor_r_add_m2_k_w,
            later.floor_r_add_m2_k_w,
            "floor_r_add_m2_k_w",
        )?;
        let wall_r_mult = checked_mul_field(self.wall_r_mult, later.wall_r_mult, "wall_r_mult")?;
        // The later patch's door representation wins and clears the other, so
        // a U-factor retrofit over an R-value retrofit (or vice versa) stays
        // mutually exclusive instead of accumulating both.
        let (door_u_w_m2_k, door_r_m2_k_w) = match (later.door_u_w_m2_k, later.door_r_m2_k_w) {
            (Some(u_factor), _) => (Some(u_factor), None),
            (None, Some(r_value)) => (None, Some(r_value)),
            (None, None) => (self.door_u_w_m2_k, self.door_r_m2_k_w),
        };
        let window_overhang = match (self.window_overhang, later.window_overhang) {
            (Some(earlier), Some(later_overhang)) => Some(WindowOverhangPatch {
                depth_m: later_overhang.depth_m,
                top_offset_m: later_overhang.top_offset_m,
                height_m: later_overhang.height_m.or(earlier.height_m),
            }),
            (earlier, later_overhang) => later_overhang.or(earlier),
        };
        let composed = Self {
            attic_r_add_m2_k_w,
            wall_r_mult,
            floor_r_add_m2_k_w,
            window_u_w_m2_k: later.window_u_w_m2_k.or(self.window_u_w_m2_k),
            window_shgc: later.window_shgc.or(self.window_shgc),
            door_u_w_m2_k,
            door_r_m2_k_w,
            window_exterior_shading_summer: later
                .window_exterior_shading_summer
                .or(self.window_exterior_shading_summer),
            window_exterior_shading_winter: later
                .window_exterior_shading_winter
                .or(self.window_exterior_shading_winter),
            window_overhang,
            ach50_new: later.ach50_new.or(self.ach50_new),
        };
        composed.validate()?;
        Ok(composed)
    }
}

/// Adds two optional additive fields, treating an unset side as zero.
///
/// Rejects a sum that overflows to a non-finite value; both sides unset
/// composes to unset.
fn checked_add_field(
    base: Option<f64>,
    later: Option<f64>,
    name: &str,
) -> Result<Option<f64>, HaresError> {
    match (base, later) {
        (None, None) => Ok(None),
        (base, later) => {
            let sum = base.unwrap_or(0.0) + later.unwrap_or(0.0);
            if !sum.is_finite() {
                return Err(HaresError::Envelope(format!(
                    "envelope patch {name} accumulated to the non-finite value {sum}; \
                     the relative R additions overflowed"
                )));
            }
            Ok(Some(sum))
        }
    }
}

/// Multiplies two optional multiplier fields, treating an unset side as one.
///
/// Rejects a product that overflows to a non-finite value or underflows to
/// zero; both sides unset composes to unset.
fn checked_mul_field(
    base: Option<f64>,
    later: Option<f64>,
    name: &str,
) -> Result<Option<f64>, HaresError> {
    match (base, later) {
        (None, None) => Ok(None),
        (base, later) => {
            let product = base.unwrap_or(1.0) * later.unwrap_or(1.0);
            if !product.is_finite() || product <= 0.0 {
                return Err(HaresError::Envelope(format!(
                    "envelope patch {name} accumulated to {product}; the multipliers \
                     overflowed to a non-finite value or underflowed to zero"
                )));
            }
            Ok(Some(product))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A patch with every field set to a representative in-domain value.
    fn populated() -> EnvelopePatch {
        EnvelopePatch {
            attic_r_add_m2_k_w: Some(3.0),
            wall_r_mult: Some(2.0),
            floor_r_add_m2_k_w: Some(1.5),
            window_u_w_m2_k: Some(1.8),
            window_shgc: Some(0.4),
            door_u_w_m2_k: Some(20.0),
            door_r_m2_k_w: None,
            window_exterior_shading_summer: Some(0.7),
            window_exterior_shading_winter: Some(0.9),
            window_overhang: Some(WindowOverhangPatch {
                depth_m: 0.6,
                top_offset_m: 0.1,
                height_m: Some(1.2),
            }),
            ach50_new: Some(2.5),
        }
    }

    /// A patch with exactly one field set, addressed by its domain name so
    /// rejection tests can iterate every field uniformly.
    fn patch_setting(name: &str, value: f64) -> EnvelopePatch {
        match name {
            "attic_r_add_m2_k_w" => EnvelopePatch {
                attic_r_add_m2_k_w: Some(value),
                ..EnvelopePatch::default()
            },
            "wall_r_mult" => EnvelopePatch {
                wall_r_mult: Some(value),
                ..EnvelopePatch::default()
            },
            "floor_r_add_m2_k_w" => EnvelopePatch {
                floor_r_add_m2_k_w: Some(value),
                ..EnvelopePatch::default()
            },
            "window_u_w_m2_k" => EnvelopePatch {
                window_u_w_m2_k: Some(value),
                ..EnvelopePatch::default()
            },
            "window_shgc" => EnvelopePatch {
                window_shgc: Some(value),
                ..EnvelopePatch::default()
            },
            "door_u_w_m2_k" => EnvelopePatch {
                door_u_w_m2_k: Some(value),
                ..EnvelopePatch::default()
            },
            "door_r_m2_k_w" => EnvelopePatch {
                door_r_m2_k_w: Some(value),
                ..EnvelopePatch::default()
            },
            "window_exterior_shading_summer" => EnvelopePatch {
                window_exterior_shading_summer: Some(value),
                ..EnvelopePatch::default()
            },
            "window_exterior_shading_winter" => EnvelopePatch {
                window_exterior_shading_winter: Some(value),
                ..EnvelopePatch::default()
            },
            "window_overhang.depth_m" => EnvelopePatch {
                window_overhang: Some(WindowOverhangPatch {
                    depth_m: value,
                    ..WindowOverhangPatch::default()
                }),
                ..EnvelopePatch::default()
            },
            "window_overhang.top_offset_m" => EnvelopePatch {
                window_overhang: Some(WindowOverhangPatch {
                    depth_m: 0.6,
                    top_offset_m: value,
                    ..WindowOverhangPatch::default()
                }),
                ..EnvelopePatch::default()
            },
            "window_overhang.height_m" => EnvelopePatch {
                window_overhang: Some(WindowOverhangPatch {
                    depth_m: 0.6,
                    top_offset_m: 0.1,
                    height_m: Some(value),
                }),
                ..EnvelopePatch::default()
            },
            "ach50_new" => EnvelopePatch {
                ach50_new: Some(value),
                ..EnvelopePatch::default()
            },
            other => panic!("unknown patch field name {other}"),
        }
    }

    /// Every f64 field of `EnvelopePatch`, addressed by the same names
    /// `patch_setting` uses.
    const EVERY_SCALAR_FIELD: &[&str] = &[
        "attic_r_add_m2_k_w",
        "wall_r_mult",
        "floor_r_add_m2_k_w",
        "window_u_w_m2_k",
        "window_shgc",
        "door_u_w_m2_k",
        "door_r_m2_k_w",
        "window_exterior_shading_summer",
        "window_exterior_shading_winter",
        "window_overhang.depth_m",
        "window_overhang.top_offset_m",
        "window_overhang.height_m",
        "ach50_new",
    ];

    fn assert_envelope_rejection<T>(result: crate::Result<T>, expected_needle: &str) {
        let err = result
            .err()
            .expect("an out-of-domain patch or composition must be rejected");
        match &err {
            HaresError::Envelope(message) => {
                assert!(
                    message.contains(expected_needle),
                    "message must name the offending field and value: {message}"
                );
            }
            other => panic!("expected HaresError::Envelope, got {other:?}"),
        }
    }

    #[test]
    fn accepts_valid_boundary_and_populated_patches() {
        populated()
            .validate()
            .expect("a populated in-domain patch must validate");

        let smallest = f64::MIN_POSITIVE;
        EnvelopePatch {
            attic_r_add_m2_k_w: Some(0.0),
            wall_r_mult: Some(1.0),
            floor_r_add_m2_k_w: Some(0.0),
            window_u_w_m2_k: Some(smallest),
            window_shgc: Some(1.0),
            door_u_w_m2_k: Some(smallest),
            door_r_m2_k_w: None,
            window_exterior_shading_summer: Some(0.0),
            window_exterior_shading_winter: Some(1.0),
            window_overhang: Some(WindowOverhangPatch {
                depth_m: 0.0,
                top_offset_m: 0.0,
                height_m: Some(smallest),
            }),
            ach50_new: Some(smallest),
        }
        .validate()
        .expect("every boundary value is in-domain");

        WindowOverhangPatch {
            depth_m: 0.0,
            top_offset_m: 0.0,
            height_m: None,
        }
        .validate()
        .expect("a clearing overhang target with derived height is in-domain");
    }

    #[test]
    fn rejects_empty_patch() {
        assert_envelope_rejection(
            EnvelopePatch::default().validate(),
            "must set at least one of attic_r_add_m2_k_w",
        );
    }

    #[test]
    fn rejects_non_finite_values_naming_field_and_value() {
        for name in EVERY_SCALAR_FIELD {
            for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
                assert_envelope_rejection(patch_setting(name, value).validate(), name);
                assert_envelope_rejection(
                    patch_setting(name, value).validate(),
                    &format!("got {value}"),
                );
            }
        }
    }

    #[test]
    fn rejects_out_of_domain_values_naming_field_and_value() {
        let cases: &[(&str, f64)] = &[
            ("attic_r_add_m2_k_w", -0.1),
            ("wall_r_mult", 0.0),
            ("wall_r_mult", -1.0),
            ("floor_r_add_m2_k_w", -0.1),
            ("window_u_w_m2_k", 0.0),
            ("window_u_w_m2_k", -2.0),
            ("window_shgc", 0.0),
            ("window_shgc", -0.1),
            ("window_shgc", 1.1),
            ("door_u_w_m2_k", 0.0),
            ("door_u_w_m2_k", -5.0),
            ("door_r_m2_k_w", 0.0),
            ("door_r_m2_k_w", -5.0),
            ("window_exterior_shading_summer", -0.1),
            ("window_exterior_shading_summer", 1.1),
            ("window_exterior_shading_winter", -0.1),
            ("window_exterior_shading_winter", 1.1),
            ("window_overhang.depth_m", -0.1),
            ("window_overhang.top_offset_m", -0.1),
            ("window_overhang.height_m", 0.0),
            ("window_overhang.height_m", -1.0),
            ("ach50_new", 0.0),
            ("ach50_new", -1.0),
        ];
        for (name, value) in cases {
            assert_envelope_rejection(patch_setting(name, *value).validate(), name);
            assert_envelope_rejection(
                patch_setting(name, *value).validate(),
                &format!("got {value}"),
            );
        }
    }

    #[test]
    fn rejects_simultaneous_door_u_factor_and_r_value() {
        let patch = EnvelopePatch {
            door_u_w_m2_k: Some(20.0),
            door_r_m2_k_w: Some(2.0),
            ..EnvelopePatch::default()
        };
        assert_envelope_rejection(
            patch.validate(),
            "door_u_w_m2_k and door_r_m2_k_w are mutually",
        );
        assert_envelope_rejection(patch.validate(), "door_u_w_m2_k = Some(20.0)");
        assert_envelope_rejection(patch.validate(), "door_r_m2_k_w = Some(2.0)");
    }

    #[test]
    fn classifies_neutral_patches_as_no_ops() {
        let neutral = EnvelopePatch {
            attic_r_add_m2_k_w: Some(0.0),
            wall_r_mult: Some(1.0),
            floor_r_add_m2_k_w: Some(0.0),
            ..EnvelopePatch::default()
        };
        neutral.validate().expect("neutral values are in-domain");
        assert!(neutral.is_no_op());
        assert!(patch_setting("attic_r_add_m2_k_w", 0.0).is_no_op());
        assert!(patch_setting("wall_r_mult", 1.0).is_no_op());
        assert!(patch_setting("floor_r_add_m2_k_w", 0.0).is_no_op());

        assert!(!patch_setting("attic_r_add_m2_k_w", 0.1).is_no_op());
        assert!(!patch_setting("wall_r_mult", 2.0).is_no_op());
        assert!(!patch_setting("floor_r_add_m2_k_w", 0.1).is_no_op());
        for name in [
            "window_u_w_m2_k",
            "window_shgc",
            "door_u_w_m2_k",
            "door_r_m2_k_w",
            "window_exterior_shading_summer",
            "window_exterior_shading_winter",
            "ach50_new",
        ] {
            let effective = match name {
                "window_shgc" => patch_setting(name, 0.5),
                "window_exterior_shading_summer" | "window_exterior_shading_winter" => {
                    patch_setting(name, 0.5)
                }
                _ => patch_setting(name, 1.0),
            };
            assert!(!effective.is_no_op(), "{name} set must be effective");
        }

        // An overhang target with zero depth clears an existing overhang, so
        // it is an effective patch even though every scalar is neutral.
        let clearing = patch_setting("window_overhang.depth_m", 0.0);
        assert!(!clearing.is_no_op());
        assert!(!patch_setting("window_overhang.depth_m", 0.6).is_no_op());
    }

    #[test]
    fn compose_accumulates_relative_r_additions_additively() {
        let base = EnvelopePatch {
            attic_r_add_m2_k_w: Some(3.0),
            floor_r_add_m2_k_w: Some(1.5),
            ..EnvelopePatch::default()
        };
        let later = EnvelopePatch {
            attic_r_add_m2_k_w: Some(2.0),
            floor_r_add_m2_k_w: Some(0.5),
            ..EnvelopePatch::default()
        };
        let composed = base
            .compose(&later)
            .expect("in-domain accumulation must compose");
        assert_eq!(composed.attic_r_add_m2_k_w, Some(5.0));
        assert_eq!(composed.floor_r_add_m2_k_w, Some(2.0));
        composed.validate().expect("the result stays in-domain");
    }

    #[test]
    fn compose_accumulates_wall_r_multiplicatively_and_reciprocal_returns_to_one() {
        let base = patch_setting("wall_r_mult", 2.0);
        let later = patch_setting("wall_r_mult", 3.0);
        let composed = base
            .compose(&later)
            .expect("in-domain multipliers must compose");
        assert_eq!(composed.wall_r_mult, Some(6.0));

        let reciprocal = composed
            .compose(&patch_setting("wall_r_mult", 1.0 / 6.0))
            .expect("a reciprocal multiplier must compose");
        assert_eq!(reciprocal.wall_r_mult, Some(1.0));
        assert!(reciprocal.is_no_op());
    }

    #[test]
    fn compose_materializes_relative_fields_from_an_unset_base() {
        let base = patch_setting("window_shgc", 0.4);
        let later = EnvelopePatch {
            attic_r_add_m2_k_w: Some(1.25),
            floor_r_add_m2_k_w: Some(0.75),
            wall_r_mult: Some(2.5),
            ..EnvelopePatch::default()
        };
        let composed = base
            .compose(&later)
            .expect("relative values must materialize from an unset base");
        assert_eq!(composed.attic_r_add_m2_k_w, Some(1.25));
        assert_eq!(composed.floor_r_add_m2_k_w, Some(0.75));
        assert_eq!(composed.wall_r_mult, Some(2.5));
        assert_eq!(composed.window_shgc, Some(0.4));
        composed
            .validate()
            .expect("the materialized relative fields stay in-domain");
    }

    #[test]
    fn compose_later_overhang_height_replaces_earlier_height() {
        let earlier = EnvelopePatch {
            window_overhang: Some(WindowOverhangPatch {
                depth_m: 0.6,
                top_offset_m: 0.1,
                height_m: Some(1.2),
            }),
            ..EnvelopePatch::default()
        };
        let later = EnvelopePatch {
            window_overhang: Some(WindowOverhangPatch {
                depth_m: 0.9,
                top_offset_m: 0.2,
                height_m: Some(2.4),
            }),
            ..EnvelopePatch::default()
        };
        let composed = earlier
            .compose(&later)
            .expect("a later overhang height must replace the earlier height");
        assert_eq!(
            composed.window_overhang,
            Some(WindowOverhangPatch {
                depth_m: 0.9,
                top_offset_m: 0.2,
                height_m: Some(2.4),
            }),
            "later overhang geometry and height must win"
        );
        composed.validate().expect("the result stays in-domain");
    }

    #[test]
    fn compose_installs_overhang_onto_a_base_without_one() {
        let base = patch_setting("attic_r_add_m2_k_w", 1.0);
        let later = EnvelopePatch {
            window_overhang: Some(WindowOverhangPatch {
                depth_m: 0.7,
                top_offset_m: 0.15,
                height_m: Some(1.8),
            }),
            ..EnvelopePatch::default()
        };
        let composed = base
            .compose(&later)
            .expect("an overhang install must compose onto a base without one");
        assert_eq!(
            composed.window_overhang,
            Some(WindowOverhangPatch {
                depth_m: 0.7,
                top_offset_m: 0.15,
                height_m: Some(1.8),
            }),
            "the later overhang target must install unchanged"
        );
        assert_eq!(composed.attic_r_add_m2_k_w, Some(1.0));
        composed.validate().expect("the result stays in-domain");
    }

    #[test]
    fn compose_resolves_absolute_targets_last_effective_wins() {
        let base = populated();
        let later = EnvelopePatch {
            window_u_w_m2_k: Some(1.2),
            window_shgc: Some(0.35),
            door_r_m2_k_w: Some(3.0),
            window_exterior_shading_summer: Some(0.5),
            window_exterior_shading_winter: Some(0.95),
            window_overhang: Some(WindowOverhangPatch {
                depth_m: 0.0,
                top_offset_m: 0.0,
                height_m: None,
            }),
            ach50_new: Some(1.5),
            ..EnvelopePatch::default()
        };
        let composed = base
            .compose(&later)
            .expect("in-domain absolute targets must compose");
        assert_eq!(composed.window_u_w_m2_k, Some(1.2));
        assert_eq!(composed.window_shgc, Some(0.35));
        assert_eq!(composed.window_exterior_shading_summer, Some(0.5));
        assert_eq!(composed.window_exterior_shading_winter, Some(0.95));
        assert_eq!(
            composed.window_overhang,
            Some(WindowOverhangPatch {
                depth_m: 0.0,
                top_offset_m: 0.0,
                height_m: Some(1.2),
            })
        );
        assert_eq!(composed.ach50_new, Some(1.5));
        // The later door R-value replaces the earlier door U-factor.
        assert_eq!(composed.door_u_w_m2_k, None);
        assert_eq!(composed.door_r_m2_k_w, Some(3.0));
        // Fields `later` leaves unset keep the base's effective values.
        assert_eq!(composed.attic_r_add_m2_k_w, base.attic_r_add_m2_k_w);
        assert_eq!(composed.wall_r_mult, base.wall_r_mult);
        assert_eq!(composed.floor_r_add_m2_k_w, base.floor_r_add_m2_k_w);
    }

    #[test]
    fn compose_preserves_overhang_height_override_across_replacement_and_clear() {
        let with_height = EnvelopePatch {
            window_overhang: Some(WindowOverhangPatch {
                depth_m: 0.8,
                top_offset_m: 0.1,
                height_m: Some(1.6),
            }),
            ..EnvelopePatch::default()
        };
        let replace_without_height = EnvelopePatch {
            window_overhang: Some(WindowOverhangPatch {
                depth_m: 1.0,
                top_offset_m: 0.2,
                height_m: None,
            }),
            ..EnvelopePatch::default()
        };
        let composed_replace = with_height
            .compose(&replace_without_height)
            .expect("overhang replacement must compose");
        assert_eq!(
            composed_replace.window_overhang,
            Some(WindowOverhangPatch {
                depth_m: 1.0,
                top_offset_m: 0.2,
                height_m: Some(1.6),
            }),
            "replacing depth/offset without height_m must carry the earlier height override"
        );

        let clear = EnvelopePatch {
            window_overhang: Some(WindowOverhangPatch::default()),
            ..EnvelopePatch::default()
        };
        let composed_clear = with_height
            .compose(&clear)
            .expect("overhang clear must compose");
        assert_eq!(
            composed_clear.window_overhang,
            Some(WindowOverhangPatch {
                depth_m: 0.0,
                top_offset_m: 0.0,
                height_m: Some(1.6),
            }),
            "clearing an overhang without height_m must carry the earlier height override"
        );
    }

    #[test]
    fn compose_keeps_absolute_targets_when_later_leaves_them_unset() {
        let base = populated();
        let later = patch_setting("attic_r_add_m2_k_w", 2.0);
        let composed = base
            .compose(&later)
            .expect("a relative-only overlay must preserve absolute targets");
        let expected = EnvelopePatch {
            attic_r_add_m2_k_w: Some(5.0),
            ..base
        };
        assert_eq!(composed, expected);
    }

    #[test]
    fn compose_replaces_door_representation_in_both_directions() {
        let r_base = patch_setting("door_r_m2_k_w", 2.0);
        let u_later = patch_setting("door_u_w_m2_k", 20.0);
        let composed = r_base
            .compose(&u_later)
            .expect("a door U-factor retrofit over an R-value retrofit must compose");
        assert_eq!(composed.door_u_w_m2_k, Some(20.0));
        assert_eq!(composed.door_r_m2_k_w, None);
        composed
            .validate()
            .expect("the composed door fields stay mutually exclusive");

        let u_base = patch_setting("door_u_w_m2_k", 20.0);
        let r_later = patch_setting("door_r_m2_k_w", 2.0);
        let composed = u_base
            .compose(&r_later)
            .expect("a door R-value retrofit over a U-factor retrofit must compose");
        assert_eq!(composed.door_u_w_m2_k, None);
        assert_eq!(composed.door_r_m2_k_w, Some(2.0));
    }

    #[test]
    fn compose_rejects_accumulation_overflow_to_non_finite() {
        let base = patch_setting("attic_r_add_m2_k_w", f64::MAX);
        let later = patch_setting("attic_r_add_m2_k_w", f64::MAX);
        assert_envelope_rejection(
            base.compose(&later),
            "attic_r_add_m2_k_w accumulated to the non-finite value",
        );

        let base = patch_setting("floor_r_add_m2_k_w", f64::MAX);
        let later = patch_setting("floor_r_add_m2_k_w", f64::MAX);
        assert_envelope_rejection(
            base.compose(&later),
            "floor_r_add_m2_k_w accumulated to the non-finite value",
        );

        let base = patch_setting("wall_r_mult", f64::MAX);
        let later = patch_setting("wall_r_mult", f64::MAX);
        assert_envelope_rejection(base.compose(&later), "wall_r_mult accumulated to inf");
    }

    #[test]
    fn compose_rejects_multiplicative_underflow_to_zero() {
        let base = patch_setting("wall_r_mult", 1e-300);
        let later = patch_setting("wall_r_mult", 1e-300);
        assert_envelope_rejection(base.compose(&later), "wall_r_mult accumulated to 0");
    }

    #[test]
    fn compose_rejects_invalid_later_patch_fail_closed() {
        let base = populated();
        let later = patch_setting("window_shgc", 1.5);
        assert_envelope_rejection(base.compose(&later), "window_shgc");

        let conflicting_doors = EnvelopePatch {
            door_u_w_m2_k: Some(20.0),
            door_r_m2_k_w: Some(2.0),
            ..EnvelopePatch::default()
        };
        assert_envelope_rejection(
            base.compose(&conflicting_doors),
            "door_u_w_m2_k and door_r_m2_k_w are mutually",
        );
        assert_envelope_rejection(
            base.compose(&EnvelopePatch::default()),
            "must set at least one of attic_r_add_m2_k_w",
        );
    }

    #[test]
    fn compose_of_neutral_overlay_preserves_the_base_exactly() {
        let base = EnvelopePatch {
            attic_r_add_m2_k_w: Some(3.5),
            wall_r_mult: Some(2.0),
            ..EnvelopePatch::default()
        };
        let later = EnvelopePatch {
            attic_r_add_m2_k_w: Some(0.0),
            floor_r_add_m2_k_w: Some(0.0),
            wall_r_mult: Some(1.0),
            ..EnvelopePatch::default()
        };
        assert!(later.is_no_op());
        let composed = base
            .compose(&later)
            .expect("a neutral overlay must compose");
        assert_eq!(composed, base);
    }

    #[test]
    fn patches_round_trip_through_postcard() {
        let cases = [
            None,
            Some(EnvelopePatch::default()),
            Some(EnvelopePatch {
                attic_r_add_m2_k_w: Some(3.0),
                ..EnvelopePatch::default()
            }),
            Some(populated()),
        ];
        for patch in cases {
            let encoded = postcard::to_allocvec(&patch).expect("postcard serialize envelope patch");
            let decoded: Option<EnvelopePatch> =
                postcard::from_bytes(&encoded).expect("postcard deserialize envelope patch");
            assert_eq!(decoded, patch);
        }
        // The unpatched state is the common case on the checkpoint path, so it
        // must stay a single byte in the non-self-describing codec; the
        // populated encoding is pinned so field-order or serde-attribute drift
        // fails loudly rather than silently changing the wire bytes.
        let encoded =
            postcard::to_allocvec(&None::<EnvelopePatch>).expect("postcard serialize None");
        assert_eq!(encoded, [0x00], "None must encode in one postcard byte");
        let encoded =
            postcard::to_allocvec(&Some(populated())).expect("postcard serialize populated");
        assert_eq!(
            encoded,
            [
                0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08, 0x40, 0x01, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x40, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xf8, 0x3f,
                0x01, 0xcd, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xfc, 0x3f, 0x01, 0x9a, 0x99, 0x99, 0x99,
                0x99, 0x99, 0xd9, 0x3f, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x34, 0x40, 0x00,
                0x01, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0xe6, 0x3f, 0x01, 0xcd, 0xcc, 0xcc, 0xcc,
                0xcc, 0xcc, 0xec, 0x3f, 0x01, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0xe3, 0x3f, 0x9a,
                0x99, 0x99, 0x99, 0x99, 0x99, 0xb9, 0x3f, 0x01, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33,
                0xf3, 0x3f, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x40,
            ],
            "the populated patch encoding must stay stable across field-order changes"
        );
    }

    #[test]
    fn patches_round_trip_through_serde_json() {
        let cases = [
            None,
            Some(EnvelopePatch::default()),
            Some(EnvelopePatch {
                wall_r_mult: Some(2.0),
                ..EnvelopePatch::default()
            }),
            Some(populated()),
        ];
        for patch in cases {
            let json = serde_json::to_string(&patch).expect("serialize envelope patch");
            let decoded: Option<EnvelopePatch> =
                serde_json::from_str(&json).expect("deserialize envelope patch");
            assert_eq!(decoded, patch);
        }
        let json = serde_json::to_string(&None::<EnvelopePatch>).expect("serialize None");
        assert_eq!(json, "null");
    }
}
