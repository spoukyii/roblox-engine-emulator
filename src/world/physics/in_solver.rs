//! What the crate `solver` has of `world::physics`, which itself is in `engine`

use super::*;
use glam::Vec3;

#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct Substep {
    #[doc(hidden)]
    pub index: usize,
    #[doc(hidden)]
    pub dt: f32,
    #[doc(hidden)]
    pub gravity: Vec3,
}

impl Substep {
    #[doc(hidden)]
    #[inline]
    pub fn duration(self, clock: rows::Clock) -> Option<(usize, f32)> {
        clock.starting(self.index).map(|stride| (stride, self.dt * stride as f32))
    }

    #[doc(hidden)]
    #[inline]
    pub fn pair(self, bodies: &Bodies, ends: [body::BodyId; 2]) -> Option<(usize, f32)> {
        let [a, b] = ends;
        if bodies.inv_mass[a] == 0.0 { return self.duration(bodies.meta[b].clock()); }
        if bodies.inv_mass[b] == 0.0 { return self.duration(bodies.meta[a].clock()); }
        let a = self.duration(bodies.meta[a].clock())?;
        let b = self.duration(bodies.meta[b].clock())?;
        Some(if a.0 >= b.0 { a } else { b })
    }

}

#[derive(Clone, Copy)]
#[doc(hidden)]
pub enum FlightShape {
    Other,
    Ball { speed_cut: f32, moment: f32 },
    Cube { speed_cut: f32, moment: f32 },
    Block { speed_cut: Vec3, moments: Vec3 },
    WeldedBoxes { speed_cut: Vec3, centre: Vec3 },
}

// On the measured cube sweeps the 60 Hz box retains half its volume at promotion,
// and the 120 Hz box retains one quarter. Each axis uses the side plus 0.6 stud.
#[doc(hidden)]
pub fn cube_stride(velocity: Vec3, cut: f32) -> usize {
    swept_box_stride(velocity, Vec3::splat(cut))
}

#[doc(hidden)]
pub fn swept_box_stride(velocity: Vec3, cut: Vec3) -> usize {
    let speed = velocity.abs();
    let overlap = |span: Vec3| {
        let fraction = (Vec3::ONE - speed / span).max(Vec3::ZERO);
        fraction.x * fraction.y * fraction.z
    };
    if overlap(2.0 * cut) > 0.5 { 4 } else if overlap(4.0 * cut) > 0.25 { 2 } else { 1 }
}

impl FlightShape {
    /// Retained volume of the padded, authored bounds, in the root's axes.
    /// Studio's spin-oblique and weld-off-centre use the root origin here,
    /// including when massless parts shift the bounds away from that origin.
    #[doc(hidden)]
    pub fn stride(self, velocity: Vec3, spin: Vec3) -> usize {
        let (cut, centre) = match self {
            Self::Other => return 4,
            Self::Cube { speed_cut, .. } | Self::Ball { speed_cut, .. } => (Vec3::splat(speed_cut), Vec3::ZERO),
            Self::Block { speed_cut, .. } => (speed_cut, Vec3::ZERO),
            Self::WeldedBoxes { speed_cut, centre } => (speed_cut, centre),
        };
        if spin == Vec3::ZERO { return swept_box_stride(velocity, cut); }
        let half = cut / 60.0;
        let retained = |dt: f32| {
            let r = glam::Mat3::from_quat(glam::Quat::from_scaled_axis(spin * dt));
            let offset = velocity * dt + (r * centre - centre);
            let rotated = r.x_axis.abs() * half.x + r.y_axis.abs() * half.y + r.z_axis.abs() * half.z;
            let overlap = (offset + rotated).min(half) - (offset - rotated).max(-half);
            let f = (overlap / (half * 2.0)).clamp(Vec3::ZERO, Vec3::ONE);
            f.x * f.y * f.z
        };
        if retained(1.0 / 60.0) > 0.5 { 4 } else if retained(1.0 / 120.0) > 0.25 { 2 } else { 1 }
    }
}
