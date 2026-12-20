#!/usr/bin/env python3
"""Local speech-to-text command for the `[stt]` slot, backed by transcribe.cpp (e.g. the Nemotron
ASR GGUF that the Handy app downloads). Prints the transcript on stdout; logs go to stderr.

  [stt]
  command = "python scripts/stt_transcribe.py {wav}"

Setup: `pip install transcribe-cpp` (wheel from github.com/handy-computer/transcribe.cpp releases),
then pass `--model <model.gguf>`, or set TRANSCRIBE_MODEL, or let this script find a *.gguf under
the Hugging Face cache (~/.cache/huggingface/hub). Works on Linux, macOS and Windows.

  python stt_transcribe.py [--model MODEL.gguf] AUDIO.wav
"""
import array, glob, os, sys, wave
from pathlib import Path

TARGET_RATE = 16000


def find_model(explicit=None):
    if explicit:
        return explicit
    env = os.environ.get("TRANSCRIBE_MODEL")
    if env:
        return env
    hub = Path(os.environ.get("HF_HOME", Path.home() / ".cache" / "huggingface")) / "hub"
    hits = sorted(glob.glob(str(hub / "models--*" / "snapshots" / "*" / "*.gguf")))
    hits = [h for h in hits if "silero" not in h.lower()]
    # Prefer ASR models by name, then anything else.
    hits.sort(key=lambda p: (not any(k in p.lower() for k in ("asr", "whisper", "parakeet", "nemotron")), p))
    if not hits:
        sys.exit("no speech model found: set TRANSCRIBE_MODEL=<model.gguf>")
    return hits[0]


def load_pcm(path):
    """Any 8/16/32-bit PCM wav -> mono float32 at 16 kHz (linear resample; fine for speech)."""
    with wave.open(path, "rb") as w:
        ch, width, rate, n = w.getnchannels(), w.getsampwidth(), w.getframerate(), w.getnframes()
        raw = w.readframes(n)
    if width == 2:
        s = array.array("h"); s.frombytes(raw); scale = 32768.0
    elif width == 4:
        s = array.array("i"); s.frombytes(raw); scale = 2147483648.0
    elif width == 1:
        s = array.array("h", (b - 128 for b in raw)); scale = 128.0
    else:
        sys.exit(f"unsupported wav sample width: {width} bytes")
    if sys.byteorder == "big" and width in (2, 4):
        s.byteswap()
    mono = [sum(s[i:i + ch]) / (ch * scale) for i in range(0, len(s) - ch + 1, ch)]
    if rate != TARGET_RATE and mono:
        out_n = int(len(mono) * TARGET_RATE / rate)
        step = rate / TARGET_RATE
        res = []
        for i in range(out_n):
            p = i * step
            j = int(p)
            f = p - j
            nxt = mono[j + 1] if j + 1 < len(mono) else mono[j]
            res.append(mono[j] * (1 - f) + nxt * f)
        mono = res
    return array.array("f", mono)


def main():
    argv = sys.argv[1:]
    model = None
    if len(argv) >= 2 and argv[0] == "--model":
        model, argv = argv[1], argv[2:]
    if len(argv) != 1:
        sys.exit("usage: stt_transcribe.py [--model MODEL.gguf] <audio.wav>")
    import transcribe_cpp  # imported late so usage errors stay cheap

    pcm = load_pcm(argv[0])
    if len(pcm) < TARGET_RATE // 10:
        print("")  # <100 ms of audio: nothing to transcribe
        return
    with transcribe_cpp.Model(find_model(model)) as m, m.session() as session:
        print(session.run(pcm).text.strip())


if __name__ == "__main__":
    main()
