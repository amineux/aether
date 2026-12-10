//! Software IEEE-754 helpers for SoftNPU.
//!
//! Integer-only `binary32` add/mul/max and `binary16` ↔ `binary32` conversion.
//! This is a **reference model** for F16/F32 jobs, not a tensor ISA, not
//! libm, and not a hard-float HAL. Round-to-nearest-even. Canonical qNaN.
//! Subnormal *inputs* are treated as signed zero (DAZ). `add_f32`/`mul_f32`
//! results below the normal range round to the nearest binary32 subnormal
//! (gradual underflow, bit-identical to host IEEE on DAZ inputs);
//! `f32_to_f16` flushes F16-subnormal results to signed zero (FTZ).

/// Canonical quiet NaN (positive).
pub const F32_QNAN: u32 = 0x7fc0_0000;
pub const F32_POS_INF: u32 = 0x7f80_0000;
pub const F32_SIGN: u32 = 0x8000_0000;

const F32_EXP_MASK: u32 = 0x7f80_0000;
const F32_FRAC_MASK: u32 = 0x007f_ffff;
const F32_HIDDEN: u32 = 0x0080_0000;
const F32_BIAS: i32 = 127;

const F16_SIGN: u16 = 0x8000;
const F16_EXP_MASK: u16 = 0x7c00;
const F16_FRAC_MASK: u16 = 0x03ff;
const F16_QNAN: u16 = 0x7e00;
const F16_POS_INF: u16 = 0x7c00;

#[inline]
fn f32_sign(x: u32) -> u32 {
    x & F32_SIGN
}

#[inline]
fn f32_exp(x: u32) -> u32 {
    (x & F32_EXP_MASK) >> 23
}

#[inline]
fn f32_frac(x: u32) -> u32 {
    x & F32_FRAC_MASK
}

#[inline]
fn pack_f32(sign: u32, exp: u32, frac: u32) -> u32 {
    (sign & F32_SIGN) | ((exp & 0xff) << 23) | (frac & F32_FRAC_MASK)
}

fn is_nan32(x: u32) -> bool {
    f32_exp(x) == 0xff && f32_frac(x) != 0
}

fn is_inf32(x: u32) -> bool {
    f32_exp(x) == 0xff && f32_frac(x) == 0
}

fn is_zero32(x: u32) -> bool {
    (x & !F32_SIGN) == 0
}

/// Treat a subnormal operand as signed zero (DAZ). Not a claim of bit-exact
/// IEEE for subnormal inputs.
fn flush32(x: u32) -> u32 {
    if f32_exp(x) == 0 {
        f32_sign(x)
    } else {
        x
    }
}

fn canon_nan32(x: u32) -> u32 {
    F32_QNAN | f32_sign(x)
}

/// Normalize a (possibly subnormal) significand. Returns (unbiased exp, 24-bit sig).
fn unpack_norm(x: u32) -> (i32, u32) {
    let e = f32_exp(x);
    let f = f32_frac(x);
    if e == 0 {
        let mut sig = f;
        let mut shift = 0i32;
        while sig != 0 && (sig & F32_HIDDEN) == 0 {
            sig <<= 1;
            shift += 1;
        }
        (1 - F32_BIAS - shift, sig)
    } else {
        (e as i32 - F32_BIAS, f | F32_HIDDEN)
    }
}

/// Pack a 24-bit significand (hidden bit set for normals) with GRS rounding.
fn pack_round(sign: u32, exp: i32, sig: u64, extra: u64) -> u32 {
    // `sig` holds the 24-bit significand in the low 24 bits after normalize.
    // `extra` is leftover bits below the significand (sticky contributor).
    let mut exp = exp;
    let mut sig = sig;
    let mut extra = extra;

    if sig == 0 {
        return sign;
    }

    // Normalize so bit 23 is set (or we are in the subnormal path).
    while sig < (F32_HIDDEN as u64) && exp > (1 - F32_BIAS) {
        sig <<= 1;
        extra <<= 1;
        exp -= 1;
        if extra & (1u64 << 63) != 0 {
            // should not happen: extra is small
            extra = u64::MAX;
        }
    }
    while sig >= ((F32_HIDDEN as u64) << 1) {
        extra = (extra >> 1) | ((sig & 1) << 63);
        sig >>= 1;
        exp += 1;
    }

    // Unbiased exponent 128 is biased 255: the Inf/NaN encoding, so it
    // already overflows (`>` here used to emit NaN for f32::MAX * 2).
    if exp >= 255 - F32_BIAS {
        return sign | F32_POS_INF;
    }

    if exp <= -F32_BIAS {
        // Result below the normal range: round to the nearest binary32
        // subnormal (gradual underflow, as host IEEE does).
        let shift = (1 - F32_BIAS - exp) as u32;
        // `sig < 2^24` here, so for shift >= 25 the value is below half
        // the smallest subnormal and rounds to signed zero.
        if shift >= 25 {
            return sign;
        }
        // `rem` are the significand bits shifted out; the guard is its top
        // bit. `extra` (bits below `sig`) only ever acts as sticky. The
        // guard used to be counted as sticky too, so exact ties rounded up
        // instead of to even.
        let rem = sig & ((1u64 << shift) - 1);
        let half = 1u64 << (shift - 1);
        sig >>= shift;
        if rem > half || (rem == half && (extra != 0 || sig & 1 == 1)) {
            sig += 1;
        }
        // Rounding the largest subnormal up carries into the smallest
        // normal. Packing that carry with exponent 0 used to mask it off
        // and return zero instead of 2^-126.
        if sig >= F32_HIDDEN as u64 {
            return pack_f32(sign, 1, 0);
        }
        return pack_f32(sign, 0, sig as u32);
    }

    // Round-to-nearest-even using leftover bits in `extra`.
    // After normalize, extra's MSB (bit 63) is the guard if we shifted;
    // when we did not, extra is the product/add residue below bit 0 of sig.
    let guard = (extra >> 63) & 1;
    let sticky = (extra << 1) != 0;
    if extra != 0 && guard == 0 && (extra >> 62) == 0 {
        // extra may be a small leftover without a dedicated guard bit.
        // Treat any non-zero extra as "greater than a tie" only if we
        // stored a true guard at bit 63. If extra is just sticky in the
        // low bits (no left-shift), round using half-ulp at bit 0.
    }
    let _ = (guard, sticky);

    // For the common path (mul/add feed extra as bits below the 24-bit sig
    // with guard at bit 63 after they left-justify), apply RNE.
    let lsb = sig & 1;
    let half = 1u64 << 63;
    if extra > half || (extra == half && lsb == 1) {
        sig += 1;
        if sig >= ((F32_HIDDEN as u64) << 1) {
            sig >>= 1;
            exp += 1;
            if exp >= 255 - F32_BIAS {
                return sign | F32_POS_INF;
            }
        }
    }

    pack_f32(sign, (exp + F32_BIAS) as u32, sig as u32)
}

/// IEEE-754 binary32 multiply (software).
pub fn mul_f32(a: u32, b: u32) -> u32 {
    let a = flush32(a);
    let b = flush32(b);
    let sign = f32_sign(a) ^ f32_sign(b);
    if is_nan32(a) {
        return canon_nan32(a);
    }
    if is_nan32(b) {
        return canon_nan32(b);
    }
    if is_inf32(a) {
        return if is_zero32(b) {
            F32_QNAN
        } else {
            sign | F32_POS_INF
        };
    }
    if is_inf32(b) {
        return if is_zero32(a) {
            F32_QNAN
        } else {
            sign | F32_POS_INF
        };
    }
    if is_zero32(a) || is_zero32(b) {
        return sign;
    }

    let (ea, sa) = unpack_norm(a);
    let (eb, sb) = unpack_norm(b);
    // 24×24 → 48-bit product. Binary point: [1,2) × [1,2) = [1,4).
    let prod = (sa as u64) * (sb as u64);
    let mut exp = ea + eb;
    if prod >= (1u64 << 47) {
        // [2,4): hidden bit at 47. 24-bit window is bits 47..24.
        exp += 1;
        let extra_low = prod & ((1u64 << 24) - 1);
        let sig = prod >> 24;
        let extra = extra_low << (64 - 24);
        return pack_round(sign, exp, sig, extra);
    }
    let extra_low = prod & ((1u64 << 23) - 1);
    let sig = prod >> 23;
    let extra = extra_low << (64 - 23);
    pack_round(sign, exp, sig, extra)
}

/// IEEE-754 binary32 add (software).
pub fn add_f32(a: u32, b: u32) -> u32 {
    let a = flush32(a);
    let b = flush32(b);
    if is_nan32(a) {
        return canon_nan32(a);
    }
    if is_nan32(b) {
        return canon_nan32(b);
    }
    if is_inf32(a) {
        if is_inf32(b) && f32_sign(a) != f32_sign(b) {
            return F32_QNAN;
        }
        return a;
    }
    if is_inf32(b) {
        return b;
    }
    if is_zero32(a) {
        return if is_zero32(b) {
            // (+0) + (−0) = +0; (−0) + (−0) = −0
            if f32_sign(a) != 0 && f32_sign(b) != 0 {
                F32_SIGN
            } else {
                0
            }
        } else {
            b
        };
    }
    if is_zero32(b) {
        return a;
    }

    // Operate on magnitudes; swap so |a| >= |b|.
    let (mut x, mut y) = if (a & !F32_SIGN) < (b & !F32_SIGN) {
        (b, a)
    } else {
        (a, b)
    };
    let sign = f32_sign(x);
    let sub = f32_sign(x) != f32_sign(y);
    x &= !F32_SIGN;
    y &= !F32_SIGN;

    let (ex, sx) = unpack_norm(x);
    let (ey, sy) = unpack_norm(y);
    let shift = (ex - ey) as u32;
    // Keep GRS in extra. Work with 24-bit sig in the high half of a 64-bit
    // register so we can shift y right and keep residue.
    let xs = (sx as u64) << 32;
    let mut ys = (sy as u64) << 32;
    if shift != 0 {
        if shift >= 64 {
            ys = 0;
        } else {
            let lost = ys & ((1u64 << shift) - 1);
            ys >>= shift;
            if lost != 0 {
                ys |= 1; // sticky in the lowest bit of the aligned field
            }
        }
    }

    if sub {
        let d = xs.wrapping_sub(ys);
        if d == 0 {
            return 0;
        }
        // Normalize: bring MSB of d to bit 32+23 = 55
        let mut d = d;
        let mut e = ex;
        while d < (1u64 << 55) {
            d <<= 1;
            e -= 1;
        }
        let sig = d >> 32;
        let extra = d << 32;
        return pack_round(sign, e, sig, extra);
    }

    let mut s = xs + ys;
    let mut e = ex;
    if s >= (1u64 << 56) {
        let extra_bit = s & 1;
        s >>= 1;
        e += 1;
        let sig = s >> 32;
        let extra = (s << 32) | extra_bit;
        return pack_round(sign, e, sig, extra);
    }
    let sig = s >> 32;
    let extra = s << 32;
    pack_round(sign, e, sig, extra)
}

/// IEEE-754 binary16 → binary32 (lossless for finite F16).
pub fn f16_to_f32(h: u16) -> u32 {
    let sign = ((h as u32) & (F16_SIGN as u32)) << 16;
    let exp = (h & F16_EXP_MASK) >> 10;
    let frac = h & F16_FRAC_MASK;
    if exp == 0 {
        if frac == 0 {
            return sign;
        }
        let mut f = frac as u32;
        let mut shift = 0u32;
        while f & 0x400 == 0 {
            f <<= 1;
            shift += 1;
        }
        f &= 0x3ff;
        let e = (1 - 15 + F32_BIAS - shift as i32) as u32;
        return pack_f32(sign, e, f << 13);
    }
    if exp == 31 {
        return if frac == 0 {
            sign | F32_POS_INF
        } else {
            F32_QNAN | sign
        };
    }
    let e = (exp as i32 - 15 + F32_BIAS) as u32;
    pack_f32(sign, e, (frac as u32) << 13)
}

/// IEEE-754 binary32 → binary16 (round-to-nearest-even).
///
/// FTZ on output: any input below the F16 minimum normal (2^-14) returns
/// signed zero; F16 subnormals are not produced.
pub fn f32_to_f16(s: u32) -> u16 {
    let sign = ((s >> 16) & (F16_SIGN as u32)) as u16;
    let exp = f32_exp(s);
    let frac = f32_frac(s);
    if exp == 0xff {
        return if frac != 0 {
            sign | F16_QNAN
        } else {
            sign | F16_POS_INF
        };
    }
    // f16_exp = (exp - 127) + 15 = exp - 112
    let e = exp as i32 - 112;
    if e >= 31 {
        return sign | F16_POS_INF;
    }
    if e <= 0 {
        // Underflow to F16 subnormal or zero.
        // Need (1−e) extra shifts of the 24-bit sig (hidden+frac).
        if exp == 0 && frac == 0 {
            return sign;
        }
        let sig = if exp == 0 { frac } else { frac | F32_HIDDEN };
        // Target: 10-bit F16 subnormal. F32 sig is 23/24 bits.
        // Value scale: shift right by (14 - unbiased_f32_exp) plus 13
        // to go from 23-bit frac to 10-bit.
        let unbiased = if exp == 0 {
            // subnormal f32: already tiny for f16
            return sign;
        } else {
            exp as i32 - F32_BIAS
        };
        // f16 subnormal: 2^{-14} * (mant/2^10)
        // f32: 2^{unbiased} * (1.frac)
        let shift = 14 + 13 - unbiased; // 23-bit → 10-bit + exp gap
        if shift >= 32 {
            return sign;
        }
        if shift <= 0 {
            // still a normal after all? treat as smallest normal path
            return sign | 0x0001;
        }
        let wide = (sig as u64) << 8;
        let lost = wide & ((1u64 << shift) - 1);
        let mut out = (wide >> shift) as u16;
        let half = 1u64 << (shift - 1);
        if lost > half || (lost == half && (out & 1) != 0) {
            out = out.saturating_add(1);
        }
        return sign | (out & F16_FRAC_MASK);
    }
    // Normal: take 10 of 23 frac bits, RNE on the rest.
    let mut f = frac >> 13;
    let rem = frac & 0x1fff;
    let half = 0x1000;
    let mut e = e as u32;
    if rem > half || (rem == half && (f & 1) != 0) {
        f += 1;
        if f == 0x400 {
            f = 0;
            e += 1;
            if e >= 31 {
                return sign | F16_POS_INF;
            }
        }
    }
    sign | ((e as u16) << 10) | (f as u16)
}

/// Multiply two F16 values via F32 software math, then round back.
pub fn mul_f16(a: u16, b: u16) -> u16 {
    f32_to_f16(mul_f32(f16_to_f32(a), f16_to_f32(b)))
}

/// Add two F16 values via F32 software math, then round back.
pub fn add_f16(a: u16, b: u16) -> u16 {
    f32_to_f16(add_f32(f16_to_f32(a), f16_to_f32(b)))
}

/// IEEE-754-ish binary32 max (software), FTZ. Prefer number over NaN;
/// `max(+0, −0) = +0`. Research SoftNPU — not a vendor FLOP.
pub fn max_f32(a: u32, b: u32) -> u32 {
    let a = flush32(a);
    let b = flush32(b);
    if is_nan32(a) {
        return if is_nan32(b) { F32_QNAN } else { b };
    }
    if is_nan32(b) {
        return a;
    }
    // SoftNPU policy: any zero vs zero yields +0 (incl. max(+0, −0)).
    if is_zero32(a) && is_zero32(b) {
        return 0;
    }
    let a_neg = f32_sign(a) != 0;
    let b_neg = f32_sign(b) != 0;
    if a_neg != b_neg {
        return if a_neg { b } else { a };
    }
    let am = a & !F32_SIGN;
    let bm = b & !F32_SIGN;
    if a_neg {
        if am <= bm {
            a
        } else {
            b
        }
    } else if am >= bm {
        a
    } else {
        b
    }
}

/// Max two F16 values via F32 software math, then round back.
pub fn max_f16(a: u16, b: u16) -> u16 {
    f32_to_f16(max_f32(f16_to_f32(a), f16_to_f32(b)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bits(v: f32) -> u32 {
        v.to_bits()
    }

    fn close_bits(got: u32, expect: u32) {
        if is_nan32(expect) {
            assert!(is_nan32(got), "expected NaN, got {got:#x}");
            return;
        }
        assert_eq!(
            got,
            expect,
            "got {got:#010x} ({}) expect {expect:#010x} ({})",
            f32::from_bits(got),
            f32::from_bits(expect)
        );
    }

    #[test]
    fn mul_known() {
        close_bits(mul_f32(bits(2.0), bits(3.0)), bits(6.0));
        close_bits(mul_f32(bits(1.5), bits(2.0)), bits(3.0));
        close_bits(mul_f32(bits(-4.0), bits(0.5)), bits(-2.0));
        close_bits(mul_f32(bits(0.0), bits(7.0)), bits(0.0));
        close_bits(mul_f32(bits(-0.0), bits(7.0)), bits(-0.0));
        close_bits(mul_f32(F32_POS_INF, bits(2.0)), F32_POS_INF);
        assert!(is_nan32(mul_f32(F32_POS_INF, 0)));
    }

    #[test]
    fn max_known() {
        close_bits(max_f32(bits(1.0), bits(2.0)), bits(2.0));
        close_bits(max_f32(bits(-1.0), bits(1.0)), bits(1.0));
        close_bits(max_f32(bits(-3.0), bits(-1.0)), bits(-1.0));
        close_bits(max_f32(0, F32_SIGN), 0);
        close_bits(max_f32(F32_SIGN, 0), 0);
        close_bits(max_f32(F32_POS_INF, bits(1.0)), F32_POS_INF);
        close_bits(max_f32(F32_QNAN, bits(2.0)), bits(2.0));
        assert_eq!(max_f16(0x3c00, 0x4000), 0x4000);
    }

    #[test]
    fn add_known() {
        close_bits(add_f32(bits(1.0), bits(2.0)), bits(3.0));
        close_bits(add_f32(bits(-1.0), bits(1.0)), bits(0.0));
        close_bits(add_f32(bits(1.5), bits(1.5)), bits(3.0));
        close_bits(add_f32(0, bits(-0.0)), 0);
        close_bits(add_f32(F32_SIGN, F32_SIGN), F32_SIGN);
        close_bits(add_f32(F32_POS_INF, bits(1.0)), F32_POS_INF);
        assert!(is_nan32(add_f32(F32_POS_INF, F32_SIGN | F32_POS_INF)));
    }

    #[test]
    fn matches_host_grid() {
        let vals = [
            0.0f32, -0.0, 1.0, -1.0, 2.0, 0.5, 0.25, 3.0, 7.0, 19.0, 0.1, 1e-6, 1e6, -3.5, 1.5,
            43.0, 50.0, 0.75, 8.0,
        ];
        for &a in &vals {
            for &b in &vals {
                close_bits(mul_f32(bits(a), bits(b)), bits(a * b));
                close_bits(add_f32(bits(a), bits(b)), bits(a + b));
                // SoftNPU max(+0, −0) = +0. Host f32::max may return either
                // signed zero when magnitudes compare equal — don't bind to it.
                let expect_max = if a == 0.0 && b == 0.0 {
                    0u32
                } else {
                    bits(a.max(b))
                };
                close_bits(max_f32(bits(a), bits(b)), expect_max);
            }
        }
    }

    #[test]
    fn f16_roundtrip_normals() {
        // 1, 2, 3, 4, −2 are exact in F16.
        for v in [1.0f32, 2.0, 3.0, 4.0, -2.0, 0.5, 0.0, -0.0] {
            let h = f32_to_f16(bits(v));
            close_bits(f16_to_f32(h), bits(v));
        }
        assert_eq!(f16_to_f32(0x3c00), bits(1.0));
        assert_eq!(f16_to_f32(0x4000), bits(2.0));
        assert_eq!(f32_to_f16(bits(1.0)), 0x3c00);
        assert_eq!(mul_f16(0x4000, 0x4200), f32_to_f16(bits(6.0))); // 2*3
    }

    /// Exact power of two as an f32 (repeated doubling/halving is exact).
    fn pow2(k: i32) -> f32 {
        let mut v = 1.0f32;
        if k >= 0 {
            for _ in 0..k {
                v *= 2.0;
            }
        } else {
            for _ in 0..(-k) {
                v *= 0.5;
            }
        }
        v
    }

    #[test]
    fn nan_inputs_return_canonical_qnan_with_sign() {
        // Signalling NaN with a payload, and a quiet NaN with a payload.
        let snan = 0x7f80_0001;
        let qnan_payload = 0x7fc1_2345;
        for nan in [snan, qnan_payload] {
            assert_eq!(mul_f32(nan, bits(2.0)), F32_QNAN);
            assert_eq!(mul_f32(bits(2.0), nan), F32_QNAN);
            assert_eq!(add_f32(nan, bits(1.0)), F32_QNAN);
            assert_eq!(add_f32(bits(1.0), nan), F32_QNAN);
            // The NaN's sign is kept; the payload is not.
            assert_eq!(mul_f32(nan | F32_SIGN, bits(2.0)), F32_QNAN | F32_SIGN);
            assert_eq!(add_f32(nan | F32_SIGN, bits(1.0)), F32_QNAN | F32_SIGN);
            // max prefers the number; NaN vs NaN is the positive canonical qNaN.
            assert_eq!(max_f32(nan, bits(-5.0)), bits(-5.0));
            assert_eq!(max_f32(bits(-5.0), nan), bits(-5.0));
            assert_eq!(max_f32(nan | F32_SIGN, snan), F32_QNAN);
        }
        // inf * 0 and inf + (-inf) are invalid: canonical positive qNaN.
        assert_eq!(mul_f32(F32_SIGN | F32_POS_INF, 0), F32_QNAN);
        assert_eq!(mul_f32(F32_SIGN, F32_POS_INF), F32_QNAN);
        assert_eq!(add_f32(F32_SIGN | F32_POS_INF, F32_POS_INF), F32_QNAN);
        // F16 NaN keeps its sign and becomes the canonical F16/F32 qNaN.
        assert_eq!(f16_to_f32(0x7c01), F32_QNAN);
        assert_eq!(f16_to_f32(0xfc01), F32_QNAN | F32_SIGN);
        assert_eq!(f32_to_f16(snan), 0x7e00);
        assert_eq!(f32_to_f16(snan | F32_SIGN), 0xfe00);
    }

    #[test]
    fn subnormal_inputs_flush_to_signed_zero() {
        let tiny = 0x0000_0001; // smallest positive f32 subnormal
                                // 2^-127, subnormal.
        let big_sub = 0x0040_0000;
        // Host IEEE would give a nonzero result for each of these; FTZ gives zero.
        assert_eq!(mul_f32(tiny, bits(pow2(100))), 0);
        assert_eq!(mul_f32(tiny | F32_SIGN, bits(pow2(100))), F32_SIGN);
        assert_eq!(add_f32(big_sub, big_sub), 0);
        assert_eq!(add_f32(big_sub | F32_SIGN, big_sub | F32_SIGN), F32_SIGN);
        // A flushed operand acts as zero next to a normal operand.
        assert_eq!(add_f32(big_sub, bits(1.0)), bits(1.0));
        assert_eq!(max_f32(big_sub, big_sub | F32_SIGN), 0);
        assert_eq!(max_f32(bits(-1.0), big_sub), 0);
        // Subnormal times infinity is zero times infinity: invalid.
        assert_eq!(mul_f32(big_sub, F32_POS_INF), F32_QNAN);
    }

    #[test]
    fn overflow_saturates_to_signed_infinity() {
        let max = bits(f32::MAX);
        assert_eq!(mul_f32(max, bits(2.0)), F32_POS_INF);
        assert_eq!(mul_f32(max, bits(-2.0)), F32_SIGN | F32_POS_INF);
        assert_eq!(add_f32(max, max), F32_POS_INF);
        assert_eq!(
            add_f32(max | F32_SIGN, max | F32_SIGN),
            F32_SIGN | F32_POS_INF
        );
        // f32::MAX has an odd significand, so MAX + half an ulp is a tie that
        // rounds up past MAX to infinity (host agrees).
        let half_ulp = bits(pow2(103)); // ulp(f32::MAX) = 2^104
        close_bits(add_f32(max, half_ulp), bits(f32::MAX + pow2(103)));
        assert_eq!(add_f32(max, half_ulp), F32_POS_INF);
        // Products far below the normal range underflow to signed zero.
        let small = bits(pow2(-100));
        close_bits(mul_f32(small, small), bits(pow2(-100) * pow2(-100)));
        assert_eq!(mul_f32(small, small | F32_SIGN), F32_SIGN);
    }

    #[test]
    fn add_and_mul_round_ties_to_even() {
        let one = bits(1.0);
        // Half an ulp of 1.0.
        let half_ulp_one = bits(pow2(-24));
        // 1 + 2^-24 is a tie; the even neighbour is 1.0.
        assert_eq!(add_f32(one, half_ulp_one), one);
        // (1 + 2^-23) + 2^-24 is a tie; the even neighbour is 1 + 2^-22.
        let odd = bits(1.0 + pow2(-23));
        assert_eq!(add_f32(odd, half_ulp_one), bits(1.0 + pow2(-22)));
        // Just above the tie rounds up.
        let above = bits(pow2(-24) + pow2(-40));
        assert_eq!(add_f32(one, above), bits(1.0 + pow2(-23)));
        // Subtraction that borrows below a power of two; compare with host.
        let tiny = bits(pow2(-25));
        close_bits(add_f32(one, tiny | F32_SIGN), bits(1.0 - pow2(-25)));
        // x - x is +0 for either sign of x.
        assert_eq!(add_f32(bits(-3.5), bits(3.5)), 0);
        assert_eq!(add_f32(bits(3.5), bits(-3.5)), 0);
        // (1 + 2^-23)^2 = 1 + 2^-22 + 2^-46: residue below half an ulp.
        close_bits(
            mul_f32(odd, odd),
            bits((1.0 + pow2(-23)) * (1.0 + pow2(-23))),
        );
        // (1 + 3*2^-23) * (1 + 2^-1) exercises the [2,4) product window.
        let a = 1.0 + 3.0 * pow2(-23);
        close_bits(mul_f32(bits(a), bits(1.5)), bits(a * 1.5));
    }

    #[test]
    fn f16_conversion_exhaustive_and_boundaries() {
        // Every F16 bit pattern: decode exactly, and encode back unchanged,
        // except that F16 subnormals do not survive the trip (FTZ on output)
        // and NaN payloads collapse to the canonical qNaN.
        for h in 0..=u16::MAX {
            let sign = h & F16_SIGN;
            let exp = (h & F16_EXP_MASK) >> 10;
            let frac = h & F16_FRAC_MASK;
            let neg = if sign != 0 { -1.0f32 } else { 1.0 };
            let f = f16_to_f32(h);
            if exp == 31 && frac != 0 {
                assert_eq!(f, F32_QNAN | ((sign as u32) << 16), "{h:#06x}");
                assert_eq!(f32_to_f16(f), sign | F16_QNAN, "{h:#06x}");
                continue;
            }
            let expect = if exp == 31 {
                neg * f32::INFINITY
            } else if exp == 0 {
                neg * (frac as f32) * pow2(-24)
            } else {
                neg * ((1024 + frac as u32) as f32) * pow2(exp as i32 - 25)
            };
            assert_eq!(f, bits(expect), "decode {h:#06x}");
            let back = f32_to_f16(f);
            if exp == 0 && frac != 0 {
                assert_eq!(back, sign, "subnormal {h:#06x} flushes");
            } else {
                assert_eq!(back, h, "round trip {h:#06x}");
            }
        }
        // Encode boundaries.
        assert_eq!(f32_to_f16(bits(65504.0)), 0x7bff); // F16 max
        assert_eq!(f32_to_f16(bits(65519.0)), 0x7bff); // below the tie
        assert_eq!(f32_to_f16(bits(65520.0)), F16_POS_INF); // tie rounds to even = inf
        assert_eq!(f32_to_f16(bits(-1.0e6)), F16_SIGN | F16_POS_INF);
        assert_eq!(f32_to_f16(bits(pow2(-14))), 0x0400); // F16 min normal
        assert_eq!(f32_to_f16(bits(pow2(-20))), 0); // F16-subnormal range: FTZ
        assert_eq!(f32_to_f16(bits(-pow2(-20))), F16_SIGN);
        // F32 subnormal input.
        assert_eq!(f32_to_f16(0x0000_0001), 0);
        // Normal-range RNE: 1 + 2^-11 ties to 1.0; 1 + 3*2^-11 ties up to 1 + 2^-9.
        assert_eq!(f32_to_f16(bits(1.0 + pow2(-11))), 0x3c00);
        assert_eq!(f32_to_f16(bits(1.0 + 3.0 * pow2(-11))), 0x3c02);
        // Mantissa carry into the exponent: 2 - 2^-12 rounds up to 2.0.
        assert_eq!(f32_to_f16(bits(2.0 - pow2(-12))), 0x4000);
    }

    #[test]
    fn mul_underflow_ties_to_even_and_carries_into_min_normal() {
        let min_normal = bits(pow2(-126));
        // (1 - 2^-24) * 2^-126 = 2^-126 - 2^-150: a tie between the largest
        // subnormal (odd) and 2^-126 (even). RNE carries into the smallest
        // normal; this used to come back as +0.
        let a = bits(1.0 - pow2(-24));
        assert_eq!(mul_f32(a, min_normal), 0x0080_0000);
        assert_eq!(mul_f32(a | F32_SIGN, min_normal), F32_SIGN | 0x0080_0000);
        // (1 - 3*2^-24) * 2^-126 is a tie between 0x7ffffe (even) and
        // 0x7fffff (odd); it used to round up to the odd neighbour.
        let b = bits(1.0 - 3.0 * pow2(-24));
        assert_eq!(mul_f32(b, min_normal), 0x007f_fffe);
        // Exact subnormal products are kept, not flushed.
        assert_eq!(mul_f32(bits(1.0 - pow2(-23)), min_normal), 0x007f_ffff);
        assert_eq!(mul_f32(bits(pow2(-70)), bits(pow2(-70))), 0x0000_0200);
        // Half the smallest subnormal ties to even (zero); just above rounds up.
        assert_eq!(mul_f32(bits(pow2(-75)), bits(pow2(-75))), 0);
        assert_eq!(mul_f32(bits(pow2(-75)), bits(pow2(-75) * 1.5)), 1);
    }

    #[test]
    fn add_has_gradual_underflow_so_x_minus_y_is_zero_only_when_equal() {
        let min_normal = bits(pow2(-126));
        // (2^-126 + 2^-149) - 2^-126 = 2^-149, the smallest subnormal.
        assert_eq!(add_f32(min_normal + 1, min_normal | F32_SIGN), 1);
        assert_eq!(
            add_f32(min_normal, (min_normal + 1) | F32_SIGN),
            F32_SIGN | 1
        );
        // 2^-125 - 1.5 * 2^-126 = 2^-127, exactly representable as a subnormal.
        assert_eq!(
            add_f32(bits(pow2(-125)), bits(1.5 * pow2(-126)) | F32_SIGN),
            0x0040_0000
        );
        // Subnormal *inputs* still read as zero (DAZ).
        assert_eq!(add_f32(1, min_normal), min_normal);
    }

    #[test]
    fn add_and_mul_match_host_ieee_bit_for_bit_near_the_underflow_boundary() {
        // Deterministic xorshift; normal operands only, so DAZ never applies
        // and the host's IEEE result (subnormals included) is the reference.
        let mut s: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        let normal = |sign: u64, exp: i32, frac: u64| -> u32 {
            ((sign as u32 & 1) << 31) | ((exp as u32) << 23) | (frac as u32 & F32_FRAC_MASK)
        };
        for _ in 0..100_000 {
            let r = next();
            // Product exponents land roughly in [2^-152, 2^-120].
            let ea = 1 + (r % 126) as i32;
            let eb = (101 - ea + ((r >> 8) % 34) as i32).clamp(1, 254);
            let a = normal(r >> 16, ea, r >> 20);
            let b = normal(r >> 17, eb, r >> 43);
            let host = (f32::from_bits(a) * f32::from_bits(b)).to_bits();
            assert_eq!(mul_f32(a, b), host, "mul {a:#010x} * {b:#010x}");
            // Sums and differences of operands near 2^-126.
            let x = normal(r >> 18, 1 + (r >> 50) as i32 % 3, r >> 21);
            let y = normal(r >> 19, 1 + (r >> 53) as i32 % 3, r >> 30);
            let host = (f32::from_bits(x) + f32::from_bits(y)).to_bits();
            assert_eq!(add_f32(x, y), host, "add {x:#010x} + {y:#010x}");
        }
    }
}
