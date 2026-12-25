//! The few vector operations the PNG filters need: SSE2 on x86-64, NEON on
//! ARM64, plain arrays elsewhere. Both are part of the base instruction set,
//! so nothing is detected at run time.
//!
//! A pixel is up to 8 bytes, passed in and out as a little-endian u64.

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)] // SAFETY: SSE2 and NEON are always present on these targets.
mod arch {
    use core::arch::x86_64::*;

    /// 16 bytes.
    #[derive(Clone, Copy)]
    pub struct U8s(__m128i);

    impl U8s {
        #[inline(always)]
        pub fn new(pixel: u64) -> Self {
            Self(unsafe { _mm_cvtsi64_si128(pixel as i64) })
        }
        #[inline(always)]
        pub fn pixel(self) -> u64 {
            (unsafe { _mm_cvtsi128_si64(self.0) }) as u64
        }
        #[inline(always)]
        pub fn add(self, other: Self) -> Self {
            Self(unsafe { _mm_add_epi8(self.0, other.0) })
        }
        /// (a + b) / 2, rounded down. pavgb rounds up.
        #[inline(always)]
        pub fn average(self, other: Self) -> Self {
            let odd = unsafe { _mm_and_si128(_mm_xor_si128(self.0, other.0), _mm_set1_epi8(1)) };
            Self(unsafe { _mm_sub_epi8(_mm_avg_epu8(self.0, other.0), odd) })
        }
    }

    /// 8 signed 16-bit lanes.
    #[derive(Clone, Copy)]
    pub struct I16s(__m128i);

    impl I16s {
        #[inline(always)]
        pub fn new(pixel: u64) -> Self {
            Self(unsafe { _mm_unpacklo_epi8(_mm_cvtsi64_si128(pixel as i64), _mm_setzero_si128()) })
        }
        /// The lanes as bytes. They must be in 0..=255.
        #[inline(always)]
        pub fn pixel(self) -> u64 {
            (unsafe { _mm_cvtsi128_si64(_mm_packus_epi16(self.0, self.0)) }) as u64
        }
        #[inline(always)]
        pub fn add(self, other: Self) -> Self {
            Self(unsafe { _mm_add_epi16(self.0, other.0) })
        }
        #[inline(always)]
        pub fn sub(self, other: Self) -> Self {
            Self(unsafe { _mm_sub_epi16(self.0, other.0) })
        }
        #[inline(always)]
        pub fn min(self, other: Self) -> Self {
            Self(unsafe { _mm_min_epi16(self.0, other.0) })
        }
        #[inline(always)]
        pub fn max(self, other: Self) -> Self {
            Self(unsafe { _mm_max_epi16(self.0, other.0) })
        }
        #[inline(always)]
        pub fn low_byte(self) -> Self {
            Self(unsafe { _mm_and_si128(self.0, _mm_set1_epi16(255)) })
        }
        /// Per lane: yes where self > other, else no.
        #[inline(always)]
        pub fn if_greater(self, other: Self, yes: Self, no: Self) -> Self {
            let mask = unsafe { _mm_cmpgt_epi16(self.0, other.0) };
            Self(unsafe { _mm_or_si128(_mm_and_si128(mask, yes.0), _mm_andnot_si128(mask, no.0)) })
        }
    }
}

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
#[allow(unsafe_code)] // SAFETY: SSE2 and NEON are always present on these targets.
mod arch {
    use core::arch::aarch64::*;

    /// 8 bytes.
    #[derive(Clone, Copy)]
    pub struct U8s(uint8x8_t);

    impl U8s {
        #[inline(always)]
        pub fn new(pixel: u64) -> Self {
            Self(unsafe { vcreate_u8(pixel) })
        }
        #[inline(always)]
        pub fn pixel(self) -> u64 {
            unsafe { vget_lane_u64::<0>(vreinterpret_u64_u8(self.0)) }
        }
        #[inline(always)]
        pub fn add(self, other: Self) -> Self {
            Self(unsafe { vadd_u8(self.0, other.0) })
        }
        /// (a + b) / 2, rounded down.
        #[inline(always)]
        pub fn average(self, other: Self) -> Self {
            Self(unsafe { vhadd_u8(self.0, other.0) })
        }
    }

    /// 8 signed 16-bit lanes.
    #[derive(Clone, Copy)]
    pub struct I16s(int16x8_t);

    impl I16s {
        #[inline(always)]
        pub fn new(pixel: u64) -> Self {
            Self(unsafe { vreinterpretq_s16_u16(vmovl_u8(vcreate_u8(pixel))) })
        }
        /// The lanes as bytes. They must be in 0..=255.
        #[inline(always)]
        pub fn pixel(self) -> u64 {
            unsafe { vget_lane_u64::<0>(vreinterpret_u64_u8(vqmovun_s16(self.0))) }
        }
        #[inline(always)]
        pub fn add(self, other: Self) -> Self {
            Self(unsafe { vaddq_s16(self.0, other.0) })
        }
        #[inline(always)]
        pub fn sub(self, other: Self) -> Self {
            Self(unsafe { vsubq_s16(self.0, other.0) })
        }
        #[inline(always)]
        pub fn min(self, other: Self) -> Self {
            Self(unsafe { vminq_s16(self.0, other.0) })
        }
        #[inline(always)]
        pub fn max(self, other: Self) -> Self {
            Self(unsafe { vmaxq_s16(self.0, other.0) })
        }
        #[inline(always)]
        pub fn low_byte(self) -> Self {
            Self(unsafe { vandq_s16(self.0, vdupq_n_s16(255)) })
        }
        /// Per lane: yes where self > other, else no.
        #[inline(always)]
        pub fn if_greater(self, other: Self, yes: Self, no: Self) -> Self {
            Self(unsafe { vbslq_s16(vcgtq_s16(self.0, other.0), yes.0, no.0) })
        }
    }
}

#[cfg(not(any(target_arch = "x86_64", all(target_arch = "aarch64", target_endian = "little"))))]
#[path = "plain.rs"]
mod arch;

pub use arch::{I16s, U8s};

// Run the plain version's tests everywhere, so it does not rot.
#[cfg(test)]
#[path = "plain.rs"]
mod plain;

#[cfg(test)]
mod tests {
    use super::{arch, plain};

    #[test]
    fn plain_and_native_agree() {
        let mut x = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for _ in 0..100_000 {
            let (a, b) = (next(), next());
            macro_rules! both {
                ($run:expr) => {{
                    let native = {
                        use arch::*;
                        $run(U8s::new(a), U8s::new(b), I16s::new(a), I16s::new(b))
                    };
                    let plain = {
                        use plain::*;
                        $run(U8s::new(a), U8s::new(b), I16s::new(a), I16s::new(b))
                    };
                    assert_eq!(native, plain);
                }};
            }
            both!(|p: U8s, q, _: I16s, _: I16s| p.add(q).pixel());
            both!(|p: U8s, q, _: I16s, _: I16s| p.average(q).pixel());
            both!(|_: U8s, _: U8s, p: I16s, q| p.add(q).low_byte().pixel());
            both!(|_: U8s, _: U8s, p: I16s, q| p.sub(q).low_byte().pixel());
            both!(|_: U8s, _: U8s, p: I16s, q: I16s| p.sub(q).if_greater(q.sub(p), p.min(q), p.max(q)).pixel());
        }
    }
}
