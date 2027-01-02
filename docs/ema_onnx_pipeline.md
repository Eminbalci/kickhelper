# EMA Lightning ONNX Pipeline

Source model repository: `ozcancelik/ema-lightning-onnx` on Hugging Face.

## Downloaded Files (`EMA_MODEL_DIR`, default `models/`)

| File | Description |
| --- | --- |
| `meta.json` | Vocabulary (`49` tokens), flow-matching `times`, `latent_dim` (`64`), `hop` (`1920`), `sample_rate` (`48000`). |
| `text.onnx` | Text encoder and duration predictor. |
| `sound.onnx` (or `fp16/sound.onnx`) | 4-step distilled DiT acoustic/flow-matching model. |
| `decoder.onnx` | HiFi-GAN style vocoder outputting 48 kHz mono waveform. |

## Stage Tensor Contracts

1. **`text.onnx`**
   - Input: `ids` (`i64`, `[1, L]`)
   - Outputs: `h` (`f32`, `[1, L, C]`), `dur` (`f32`, `[1, L]`)
2. **Alignment Planner (`build_plan`)**
   - Scales `dur` by `1.0 / speed`.
   - Clamps each word to `[1, 250]` frames and total chunk to `3000` frames.
   - Builds `cg` (`f32`, `[1, L]`), `fg` (`f32`, `[1, T]`), `cw` (`i64`, `[1, L]`), `fw` (`i64`, `[1, T]`).
3. **`sound.onnx`**
   - Inputs: `h`, `cg`, `fg`, `cw`, `fw`, `noise` (`f32`, `[1, n_steps, T, latent_dim]`)
   - Output: `latents` (`f32`, `[1, T, latent_dim]`)
4. **`decoder.onnx`**
   - Input: `z` (`f32`, `[1, latent_dim, window_with_context]`)
   - Output: `audio` (`f32`, sliced by `(s - a) * hop .. (e - a) * hop`)
   - Window sizes: first window `25` frames (~1s for low TTFA), subsequent windows `100` frames (~4s), context `8` frames per side.

## Text Frontend (`src/frontend.rs`)

### Number & Currency Verbalizer (`expand_numbers_and_currencies`)

Executed both **before** and **after** `normalizer_tr::normalize()` so digits surviving normalizer passes are still expanded:

- Converts integers from `0` to `999 milyar` using Turkish scale rules (`bin` without leading `bir`, `milyon`, `milyar`).
- Converts decimal fractions preserving leading zeros after the decimal separator:
  - `1,05 PLN` -> `bir virgül sıfır beş polonya zlotisi`
  - `€15.50` -> `on beş virgül beş euro`
  - `100,25 TL` -> `yüz virgül yirmi beş türk lirası`
- Recognizes suffix, prefix, and standalone currency codes/symbols:
  - `PLN`/`zł`/`zl` -> `polonya zlotisi`
  - `EUR`/`€` -> `euro`
  - `USD`/`$` -> `dolar`
  - `GBP`/`£` -> `sterlin`
  - `TRY`/`TL`/`₺` -> `türk lirası`
  - `CHF` (`isviçre frangı`), `CAD` (`kanada doları`), `AUD` (`avustralya doları`), `JPY`/`¥` (`japon yeni`), `RUB` (`rus rublesi`), `SEK` (`isveç kronu`), `NOK` (`norveç kronu`), `DKK` (`danimarka kronu`), `CZK` (`çek korunası`), `HUF` (`macar forinti`), `RON` (`romen leyi`), `BGN` (`bulgar levası`), `UAH` (`ukrayna grivnası`), `AZN` (`azerbaycan manatı`).

### Normalization & Chunking

- Runs `normalizer_tr::Normalizer` in 8 KiB whitespace-aligned blocks.
- Maps Turkish uppercase `İ -> i` and `I -> ı` before lowercase conversion.
- Preserves Turkish letters `çğıöşü` and strips combining marks (NFKD) from foreign Latin characters.
- Splits long text on sentence, clause, or word boundaries up to `min(250, 18 * 10 * speed)` characters.

## OBS `/audio` WAV Encoding (`src/overlay.rs`)

When `audio_overlay_only` is active, raw `f32` PCM samples from `EmaEngine` are clamped to `[-1.0, 1.0]`, quantized to little-endian 16-bit signed PCM mono WAV (`48000 Hz`), placed in the rolling `AudioStore`, and dispatched to `/audio` via SSE `{"kind":"audio","text":"/audio-data/<id>"}`.
