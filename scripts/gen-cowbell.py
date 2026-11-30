#!/usr/bin/env python3
"""Generates a synthesized 808-style cowbell hit for Bloom's own starter
content (`data/plugins/bloom/_samples/cowbell.wav`) — two square
oscillators a dissonant interval apart, summed and given a short decay,
the same classic recipe real 808/909-style cowbells use.

Written here (committed to git, unlike the rest of `data/plugins/bloom/`'s
sample references, which point at the LMMS library under the gitignored
`data/samples/`) because it's original synthesis with no licensing
question at all — see `data/plugins/bloom/_samples/README.md`. Re-run
after changing the constants below:

    python3 scripts/gen-cowbell.py
"""
import math
import struct
import wave
from pathlib import Path

OUT = Path(__file__).resolve().parent.parent / 'data' / 'plugins' / 'bloom' / '_samples' / 'cowbell.wav'
SAMPLE_RATE = 44100
DURATION_SECS = 0.35
FREQ_A = 587.0  # the two square oscillators' frequencies — a dissonant
FREQ_B = 845.0  # interval apart, same as a real 808/909 cowbell's pair.
DECAY_RATE = 13.0  # exponential decay, per second
PEAK_AMPLITUDE = 0.85  # of full 16-bit scale, leaving headroom


def square(phase: float) -> float:
    return 1.0 if (phase % 1.0) < 0.5 else -1.0


def main() -> None:
    frame_count = int(SAMPLE_RATE * DURATION_SECS)
    samples = []
    for i in range(frame_count):
        t = i / SAMPLE_RATE
        decay = math.exp(-DECAY_RATE * t)
        value = 0.5 * square(FREQ_A * t) + 0.5 * square(FREQ_B * t)
        samples.append(value * decay * PEAK_AMPLITUDE)

    peak = max(abs(s) for s in samples) or 1.0
    scale = PEAK_AMPLITUDE / peak
    frames = b''.join(struct.pack('<h', int(max(-1.0, min(1.0, s * scale)) * 32767)) for s in samples)

    OUT.parent.mkdir(parents=True, exist_ok=True)
    with wave.open(str(OUT), 'wb') as f:
        f.setnchannels(1)
        f.setsampwidth(2)
        f.setframerate(SAMPLE_RATE)
        f.writeframes(frames)
    print(f'wrote {OUT} ({frame_count} frames, {DURATION_SECS}s)')


if __name__ == '__main__':
    main()
