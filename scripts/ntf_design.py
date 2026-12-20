#!/usr/bin/env python3
"""Design noise transfer functions for the 1-bit sigma-delta modulators.

For each (order, H-inf) configuration and each DSD rate this script:
  1. places NTF zeros on the unit circle at Gauss-Legendre nodes scaled to the
     audio band (classic optimal zero placement, minimizes in-band noise power),
  2. places poles as a Butterworth highpass, with the cutoff bisected until the
     out-of-band gain max|NTF(e^jw)| hits the target H-inf (Lee criterion),
  3. converts to the error-feedback form H_f = 1 - NTF = (A - B)/A,
  4. simulates the 1-bit modulator (same arithmetic as the Rust engine) on a
     1 kHz tone to verify stability and measure in-band SNR,
  5. writes modulators/<name>.toml consumed by dsp-core.

Usage: python3 scripts/ntf_design.py [outdir]
"""

import sys
from pathlib import Path

import numpy as np
from numpy.polynomial import legendre
from scipy import signal

DSD64 = 2_822_400
DSD128 = 5_644_800
FB = 22_050.0  # protected band edge, Hz


def ntf_zeros(order: int, fs: float) -> np.ndarray:
    """Optimized NTF zeros: Gauss-Legendre nodes scaled to the band [0, FB]."""
    coeffs = np.zeros(order + 1)
    coeffs[order] = 1.0
    nodes = legendre.legroots(coeffs)  # in [-1, 1], symmetric, 0 for odd order
    freqs = nodes * FB  # signed frequencies
    return np.exp(1j * 2.0 * np.pi * freqs / fs)


def butterworth_poles(order: int, fc: float, fs: float) -> np.ndarray:
    z, p, k = signal.butter(order, fc / (fs / 2.0), btype="highpass", output="zpk")
    return p


def ntf_hinf(zeros: np.ndarray, poles: np.ndarray) -> float:
    w = np.linspace(0.0, np.pi, 20001)
    ejw = np.exp(1j * w)
    num = np.ones_like(ejw)
    for z0 in zeros:
        num *= ejw - z0
    den = np.ones_like(ejw)
    for p0 in poles:
        den *= ejw - p0
    return float(np.max(np.abs(num / den)))


def design(order: int, hinf_target: float, fs: float):
    zeros = ntf_zeros(order, fs)
    lo, hi = FB, fs / 2.5
    poles = None
    for _ in range(80):
        fc = 0.5 * (lo + hi)
        poles = butterworth_poles(order, fc, fs)
        h = ntf_hinf(zeros, poles)
        if h > hinf_target:
            hi = fc
        else:
            lo = fc
        if abs(h - hinf_target) < 1e-6:
            break
    b = np.real(np.poly(zeros))  # monic
    a = np.real(np.poly(poles))  # monic
    return b, a


def ntf_sections(order: int, hinf_target: float, fs: float):
    """Design the NTF directly as cascaded biquad sections.

    Each conjugate zero pair z = e^(+-j theta) is stored as the numerator
    1 - 2 cos(theta) z^-1 + z^-2, whose roots sit EXACTLY on the unit circle
    for any rounded cos(theta): the notch depth is structural, immune to
    coefficient quantization (unlike expanded polynomials, factored zeros or
    partial fractions, which all floor the in-band noise). Poles are paired
    with the nearest zeros by angle. Returns rows [b1, b2, a1, a2] with
    b0 = 1 implicit, plus reference (b, a) polynomials.
    """
    b, a = design(order, hinf_target, fs)
    zeros = ntf_zeros(order, fs)
    poles = np.roots(a)

    def angle_key(c):
        return abs(np.angle(c))

    zs = sorted([z for z in zeros if z.imag > 1e-12], key=angle_key)
    z_real = [z for z in zeros if abs(z.imag) <= 1e-12]
    ps = sorted([p for p in poles if p.imag > 1e-12], key=angle_key)
    p_real = [p for p in poles if abs(p.imag) <= 1e-12]

    rows = []
    if order % 2 == 1:
        # First-order section: zero at DC (exact), the real pole.
        assert len(z_real) == 1 and len(p_real) == 1
        rows.append([-1.0, 0.0, -float(np.real(p_real[0])), 0.0])
    else:
        assert not z_real and not p_real
    for z, p in zip(zs, ps):
        b1 = -2.0 * float(np.cos(np.angle(z)))
        b2 = 1.0
        a1 = -2.0 * float(p.real)
        a2 = float(abs(p) ** 2)
        rows.append([b1, b2, a1, a2])
    return np.array(rows), b, a


def cascade_check(sections: np.ndarray, b: np.ndarray, a: np.ndarray, fs: float):
    """Verify the cascade matches the designed NTF."""
    for f_hz in (100.0, 1000.0, 10_000.0, 20_000.0, 100_000.0, fs / 4):
        zi = np.exp(1j * 2 * np.pi * f_hz / fs)
        ntf = 1.0 + 0.0j
        for b1, b2, a1, a2 in sections:
            ntf *= (1.0 + b1 / zi + b2 / zi**2) / (1.0 + a1 / zi + a2 / zi**2)
        ntf_ref = np.polyval(b, zi) / np.polyval(a, zi)
        # The expanded-polynomial reference carries ~1e-9 absolute evaluation
        # error, so only out-of-band values are precise enough to compare
        # tightly; in-band, just require the cascade notch to be at least as
        # deep as whatever the reference can resolve.
        if abs(ntf_ref) > 1e-3:
            err = abs(ntf - ntf_ref) / abs(ntf_ref)
            assert err < 1e-3, f"cascade mismatch at {f_hz}: rel {err}"
        else:
            assert abs(ntf) < max(3.0 * abs(ntf_ref), 2e-6), \
                f"cascade notch missing at {f_hz}: {abs(ntf)} vs ref {abs(ntf_ref)}"


def simulate(sections: np.ndarray, fs: float, amp: float, f0: float = 1000.0,
             n: int = 1 << 20, clamp: float = 2.0):
    """Error-feedback 1-bit modulator, same arithmetic as the Rust engine.

    The NTF runs as a cascade of DF2T biquads with b0 = 1; the feedback signal
    is f = -(sum of first states), which depends only on past errors:
      y = u - f ; v = sign(y) ; e = v - y ; cascade update with input e.
    """
    nsec = len(sections)
    s1 = np.zeros(nsec)
    s2 = np.zeros(nsec)
    v = np.empty(n)
    t = np.arange(n) / fs
    u = amp * np.sin(2 * np.pi * f0 * t)
    overloads = 0
    for i in range(n):
        f = -np.sum(s1)
        y = u[i] - f
        vi = 1.0 if y >= 0 else -1.0
        e = vi - y
        if abs(y) > clamp:
            overloads += 1
            e = vi - np.clip(y, -clamp, clamp)
        x = e
        for j in range(nsec):
            b1, b2, a1, a2 = sections[j]
            pj = x + s1[j]
            s1[j] = b1 * x - a1 * pj + s2[j]
            s2[j] = b2 * x - a2 * pj
            x = pj
        v[i] = vi
    return v, u, overloads


def inband_snr(v: np.ndarray, u: np.ndarray, fs: float, f0: float = 1000.0):
    """SNR vs the in-band noise.

    The tone and low harmonics are removed by exact least squares (a naive
    correlation fit over a non-integer number of cycles is biased by
    O(1/(N sin w))), then the residual is brickwall-limited to 30 kHz with a
    full-length FFT before Welch: without this, the Hann window skirt of the
    ~0 dBFS out-of-band noise mountain floors the in-band bins near -100 dB
    no matter how clean the modulator is."""
    # Skip the modulator settling transient, then decimate to 88.2 kHz with a
    # -180 dB Kaiser polyphase filter (time domain: no circular-FFT edge
    # splatter, and the out-of-band noise mountain is simply gone). Only then
    # fit the tone (the implicit rectangular window of least squares has
    # Dirichlet skirts falling 6 dB/octave, so fitting against the mountain
    # biases the amplitude by ~1e-6) and Welch the residual.
    settle = min(len(v) // 4, 1 << 17)
    down = int(round(fs / 88_200.0))
    x = signal.resample_poly(v[settle:], 1, down, window=("kaiser", 18.0))
    fs_d = fs / down
    trim = min(8192, len(x) // 4)
    x = x[trim:len(x) - trim]
    n = len(x)
    assert n >= 1 << 14, f"analysis window too short ({n} samples at {fs_d} Hz)"

    t = np.arange(n) / fs_d
    amp = 0.0
    for h in (1.0, 2.0, 3.0, 4.0, 5.0):
        c = np.cos(2 * np.pi * h * f0 * t)
        s = np.sin(2 * np.pi * h * f0 * t)
        g = np.column_stack([c, s, np.ones(n)])
        coef, *_ = np.linalg.lstsq(g, x, rcond=None)
        x = x - coef[0] * c - coef[1] * s
        if h == 1.0:
            amp = float(np.hypot(coef[0], coef[1]))
    x -= np.mean(x)
    nseg = 1 << 13
    f, pxx = signal.welch(x, fs=fs_d, window="hann", nperseg=nseg, noverlap=nseg // 2)
    band = (f >= 20.0) & (f <= 20_000.0)
    noise = np.trapezoid(pxx[band], f[band])
    return 10.0 * np.log10((amp * amp / 2.0) / noise)


def max_stable_input(sections, fs) -> float:
    """Binary search the largest tone amplitude with zero overloads (short sim)."""
    lo, hi = 0.1, 0.95
    for _ in range(12):
        mid = 0.5 * (lo + hi)
        _, _, ov = simulate(sections, fs, mid, n=1 << 17)
        if ov > 0:
            hi = mid
        else:
            lo = mid
    return lo


def fmt_array(x) -> str:
    return "[" + ", ".join(f"{float(v)!r}" for v in x) + "]"


def main():
    outdir = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(__file__).parent.parent / "modulators"
    outdir.mkdir(parents=True, exist_ok=True)

    configs = [
        ("crfb5", 5, 1.5),
        ("crfb7", 7, 1.5),
        ("crfb9", 9, 1.35),
    ]
    for name, order, hinf in configs:
        sections = {}
        safe_inputs = []
        for tag, fs in (("dsd64", DSD64), ("dsd128", DSD128)):
            rows, b, a = ntf_sections(order, hinf, fs)
            cascade_check(rows, b, a, fs)
            ms = max_stable_input(rows, fs)
            safe = round(min(0.60, ms * 0.9), 3)
            # Quote SNR at -6 dB program level (0.25 modulation when PCM full
            # scale maps to 0.5): modulator noise rises sharply near the
            # stability edge, so measuring at 0.9*max_stable is meaningless.
            amp = 0.25
            n_sim = 1 << 21 if fs == DSD64 else 1 << 22
            v, u, ov = simulate(rows, fs, amp, n=n_sim)
            snr = inband_snr(v, u, fs)
            print(f"{name} {tag}: Hinf={hinf} max_stable~{ms:.3f} safe={safe} "
                  f"SNR@0.25mod={snr:.1f} dB overloads={ov}")
            assert ov == 0, f"{name} {tag} unstable at amp {amp}"
            sections[tag] = (fs, rows, snr)
            safe_inputs.append(safe)

        max_input = min(safe_inputs)
        with open(outdir / f"{name}.toml", "w") as fh:
            fh.write(f'name = "{name}"\n')
            fh.write(f"order = {order}\n")
            fh.write(f"hinf = {hinf}\n")
            fh.write(f"max_input = {max_input}\n")
            fh.write(
                'description = "order-%d NTF, optimized (Gauss-Legendre) zeros over 0-22.05 kHz, '
                'Butterworth poles at Hinf=%s; error-feedback realization, '
                'NTF biquad cascade with structural unit-circle zeros"\n' % (order, hinf)
            )
            for tag, (fs, rows, snr) in sections.items():
                fh.write(f"\n[{tag}]\n")
                fh.write(f"fs = {fs}\n")
                fh.write(f"snr_db = {snr:.1f}\n")
                fh.write("sections = [\n")
                for row in rows:
                    fh.write(f"  {fmt_array(row)},\n")
                fh.write("]\n")
        print(f"wrote {outdir / (name + '.toml')} (max_input={max_input})")

        # Pruned-trellis variants of the order-7 design (same NTF, searched
        # bit decisions). Sizes fixed by `dsd-tool bench` on the 7600X3D:
        # m=4/depth 24 runs 1.5x realtime at DSD128 (live-capable); m=16 is
        # ~5x too slow live but gains ~7 dB SNR for offline rendering.
        if name == "crfb7":
            src = (outdir / "crfb7.toml").read_text()
            for m, depth, extra in ((4, 24, ""), (16, 32, "offline_only = true\n")):
                t = src.replace('name = "crfb7"', f'name = "trellis7-m{m}"', 1)
                t = t.replace(
                    'description = "order-7',
                    f"trellis = {{ paths = {m}, depth = {depth} }}\n{extra}"
                    'description = "pruned-trellis order-7',
                    1,
                )
                (outdir / f"trellis7-m{m}.toml").write_text(t)
                print(f"wrote {outdir / f'trellis7-m{m}.toml'}")


if __name__ == "__main__":
    main()
