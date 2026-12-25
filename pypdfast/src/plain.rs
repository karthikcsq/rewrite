//! The operations of simd.rs without vector instructions.
use core::array::from_fn;

#[derive(Clone, Copy)]
pub struct U8s([u8; 8]);

impl U8s {
    #[inline(always)]
    pub fn new(pixel: u64) -> Self {
        Self(pixel.to_le_bytes())
    }
    #[inline(always)]
    pub fn pixel(self) -> u64 {
        u64::from_le_bytes(self.0)
    }
    #[inline(always)]
    pub fn add(self, other: Self) -> Self {
        Self(from_fn(|i| self.0[i].wrapping_add(other.0[i])))
    }
    #[inline(always)]
    pub fn average(self, other: Self) -> Self {
        Self(from_fn(|i| ((self.0[i] as u16 + other.0[i] as u16) / 2) as u8))
    }
}

#[derive(Clone, Copy)]
pub struct I16s([i16; 8]);

impl I16s {
    #[inline(always)]
    pub fn new(pixel: u64) -> Self {
        Self(pixel.to_le_bytes().map(i16::from))
    }
    #[inline(always)]
    pub fn pixel(self) -> u64 {
        u64::from_le_bytes(self.0.map(|lane| lane as u8))
    }
    #[inline(always)]
    pub fn add(self, other: Self) -> Self {
        Self(from_fn(|i| self.0[i].wrapping_add(other.0[i])))
    }
    #[inline(always)]
    pub fn sub(self, other: Self) -> Self {
        Self(from_fn(|i| self.0[i].wrapping_sub(other.0[i])))
    }
    #[inline(always)]
    pub fn min(self, other: Self) -> Self {
        Self(from_fn(|i| self.0[i].min(other.0[i])))
    }
    #[inline(always)]
    pub fn max(self, other: Self) -> Self {
        Self(from_fn(|i| self.0[i].max(other.0[i])))
    }
    #[inline(always)]
    pub fn low_byte(self) -> Self {
        Self(self.0.map(|lane| lane & 255))
    }
    #[inline(always)]
    pub fn if_greater(self, other: Self, yes: Self, no: Self) -> Self {
        Self(from_fn(|i| if self.0[i] > other.0[i] { yes.0[i] } else { no.0[i] }))
    }
}
