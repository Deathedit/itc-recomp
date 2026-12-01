//! Inverse MDCT: FFmpeg's `ff_mdct_init` and `ff_imdct_half_c`
//! (mdct_template.c), on top of a plain radix-2 complex FFT in place of
//! FFmpeg's split-radix `fft_calc` (same transform, different algorithm and
//! data order: FFmpeg's pre-rotation stores through `revtab`, here the FFT
//! takes natural order input).

#[derive(Clone, Copy, Default, Debug)]
struct Complex {
    re: f32,
    im: f32,
}

/// An `n`-point complex FFT computing X[k] = sum x[j] e^{+2 pi i jk/n} (the
/// direction FFmpeg's `ff_fft_init(.., inverse = 1)` computes), unscaled.
struct Fft {
    n: usize,
    /// Bit reversal permutation.
    rev: Vec<u16>,
    /// e^{+2 pi i k/n} for k < n/2.
    twiddle: Vec<Complex>,
}

impl Fft {
    fn new(bits: u32) -> Fft {
        let n = 1usize << bits;
        let rev = (0..n)
            .map(|i| {
                if bits == 0 {
                    0
                } else {
                    ((i as u32).reverse_bits() >> (32 - bits)) as u16
                }
            })
            .collect();
        let twiddle = (0..n / 2)
            .map(|k| {
                let a = 2.0 * std::f64::consts::PI * k as f64 / n as f64;
                Complex {
                    re: a.cos() as f32,
                    im: a.sin() as f32,
                }
            })
            .collect();
        Fft { n, rev, twiddle }
    }

    fn run(&self, z: &mut [Complex]) {
        let n = self.n;
        for i in 0..n {
            let j = self.rev[i] as usize;
            if i < j {
                z.swap(i, j);
            }
        }
        let mut len = 2;
        while len <= n {
            let half = len / 2;
            let step = n / len;
            for start in (0..n).step_by(len) {
                for k in 0..half {
                    let w = self.twiddle[k * step];
                    let a = z[start + k];
                    let b = z[start + k + half];
                    let t = Complex {
                        re: b.re * w.re - b.im * w.im,
                        im: b.re * w.im + b.im * w.re,
                    };
                    z[start + k] = Complex {
                        re: a.re + t.re,
                        im: a.im + t.im,
                    };
                    z[start + k + half] = Complex {
                        re: a.re - t.re,
                        im: a.im - t.im,
                    };
                }
            }
            len <<= 1;
        }
    }
}

/// One IMDCT size (`FFTContext` after `ff_mdct_init(s, nbits, 1, scale)`).
pub struct Imdct {
    bits: u32,
    tcos: Vec<f32>,
    tsin: Vec<f32>,
    fft: Fft,
}

impl Imdct {
    /// `ff_mdct_init(nbits, inverse = 1, scale)`: an IMDCT of N = 2^nbits
    /// (N/2 coefficients in, N/2 samples out of `half`).
    pub fn new(nbits: u32, scale: f64) -> Imdct {
        let n = 1usize << nbits;
        let n4 = n >> 2;
        let theta = 1.0 / 8.0 + if scale < 0.0 { n4 as f64 } else { 0.0 };
        let scale = scale.abs().sqrt();
        let mut tcos = Vec::with_capacity(n4);
        let mut tsin = Vec::with_capacity(n4);
        for i in 0..n4 {
            let alpha = 2.0 * std::f64::consts::PI * (i as f64 + theta) / n as f64;
            tcos.push((-alpha.cos() * scale) as f32);
            tsin.push((-alpha.sin() * scale) as f32);
        }
        Imdct {
            bits: nbits,
            tcos,
            tsin,
            fft: Fft::new(nbits - 2),
        }
    }

    /// `ff_imdct_half_c`: the middle half of the IMDCT of `input` (N/2
    /// coefficients) into `output` (N/2 samples).
    pub fn half(&self, output: &mut [f32], input: &[f32]) {
        let n = 1usize << self.bits;
        let n2 = n >> 1;
        let n4 = n >> 2;
        let n8 = n >> 3;
        let (tcos, tsin) = (&self.tcos, &self.tsin);
        assert!(output.len() >= n2 && input.len() >= n2);

        let mut z = [Complex::default(); 256];
        let z = &mut z[..n4];
        // Pre rotation.
        for k in 0..n4 {
            let in1 = input[2 * k];
            let in2 = input[n2 - 1 - 2 * k];
            // CMUL(z.re, z.im, in2, in1, tcos[k], tsin[k])
            z[k] = Complex {
                re: in2 * tcos[k] - in1 * tsin[k],
                im: in2 * tsin[k] + in1 * tcos[k],
            };
        }
        self.fft.run(z);
        // Post rotation + reordering.
        for k in 0..n8 {
            let a = z[n8 - k - 1];
            let b = z[n8 + k];
            let (sa, ca) = (tsin[n8 - k - 1], tcos[n8 - k - 1]);
            let (sb, cb) = (tsin[n8 + k], tcos[n8 + k]);
            // CMUL(r0, i1, a.im, a.re, sa, ca)
            let r0 = a.im * sa - a.re * ca;
            let i1 = a.im * ca + a.re * sa;
            // CMUL(r1, i0, b.im, b.re, sb, cb)
            let r1 = b.im * sb - b.re * cb;
            let i0 = b.im * cb + b.re * sb;
            z[n8 - k - 1] = Complex { re: r0, im: i0 };
            z[n8 + k] = Complex { re: r1, im: i1 };
        }
        for (k, c) in z.iter().enumerate() {
            output[2 * k] = c.re;
            output[2 * k + 1] = c.im;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// FFmpeg's `imdct_ref` (libavcodec/tests/fft.c), times `scale`: the full
    /// N-sample IMDCT.
    fn imdct_ref(input: &[f64], nbits: u32, scale: f64) -> Vec<f64> {
        let n = 1usize << nbits;
        (0..n)
            .map(|i| {
                let mut sum = 0.0;
                for (k, &x) in input.iter().enumerate().take(n / 2) {
                    let a = ((2 * i + 1 + n / 2) * (2 * k + 1)) as f64;
                    sum += (std::f64::consts::PI * a / (2 * n) as f64).cos() * x;
                }
                -sum * scale
            })
            .collect()
    }

    #[test]
    fn imdct_half_matches_reference() {
        let mut seed: u32 = 12345;
        let mut rand = move || {
            seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
            ((seed >> 8) as f64 / (1u32 << 24) as f64) * 2.0 - 1.0
        };
        for nbits in 3..=10u32 {
            let n = 1usize << nbits;
            for &scale in &[1.0, 1.0 / 128.0 / 32768.0] {
                let input: Vec<f64> = (0..n / 2).map(|_| rand() * 1000.0).collect();
                let input32: Vec<f32> = input.iter().map(|&x| x as f32).collect();
                let m = Imdct::new(nbits, scale);
                let mut out = vec![0f32; n / 2];
                m.half(&mut out, &input32);
                let want = imdct_ref(&input, nbits, scale);
                let peak = want.iter().fold(0f64, |a, &b| a.max(b.abs()));
                for i in 0..n / 2 {
                    let w = want[n / 4 + i];
                    let err = (out[i] as f64 - w).abs();
                    assert!(err <= peak * 1e-5, "nbits {nbits} i {i}: {} vs {w}", out[i]);
                }
            }
        }
    }
}
