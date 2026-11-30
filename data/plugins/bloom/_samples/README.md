# Bloom's own synthesized samples

Unlike the rest of `data/plugins/bloom/`, whose presets point at the LMMS
sample library under the gitignored `data/samples/Old Samples/`, the audio
files in this folder are generated here (`scripts/gen-*.py`) and committed
to git — original synthesis, no third-party licensing question, so they
can actually ship with a fresh clone instead of depending on a sample
library that isn't in the repo.

- `cowbell.wav` — `scripts/gen-cowbell.py`. A classic two-square-oscillator
  808/909-style cowbell hit.
