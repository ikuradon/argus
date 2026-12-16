# Language-ID bench on a sample of production posts (texts stay local; only counts are printed).
import json, sys, time, random, re, unicodedata
import fasttext, pycld2
from lingua import LanguageDetectorBuilder, Language

bulk, ftz, n = sys.argv[1], sys.argv[2], int(sys.argv[3])
random.seed(1)
files = sorted(__import__("glob").glob(bulk + "/*.ndjson"))
posts = []
for f in random.sample(files, 40):
  for i, l in enumerate(open(f)):
    if i % 2 and random.random() < 0.02:
      d = json.loads(l)
      if d["kind"] == 1 and d["content"].strip():
        posts.append(d["content"])
posts = posts[:n]
URL = re.compile(r"(https?|nostr):\S+")


def clean(t):
  return URL.sub(" ", t).replace("\n", " ").strip()


KANA = re.compile(r"[ぁ-ヿｦ-ﾟ]")
HANGUL = re.compile(r"[가-힯]")
HAN = re.compile(r"[一-鿿]")
LAT = re.compile(r"[A-Za-z]")


def script(t):
  if KANA.search(t):
    return "ja"
  if HANGUL.search(t):
    return "ko"
  if HAN.search(t):
    return "han"
  if LAT.search(t):
    return "latin"
  return "none"


ft = fasttext.load_model(ftz)
lg = LanguageDetectorBuilder.from_all_languages().with_low_accuracy_mode().build()
lgh = LanguageDetectorBuilder.from_all_languages().build()


def f_ft(t):
  return ft.predict(t, k=1)[0][0].replace("__label__", "")


def f_cld(t):
  try:
    r = pycld2.detect(t, bestEffort=True)
    return r[2][0][1] if r[2][0][1] != "un" else "un"
  except Exception:
    return "err"


def f_lgh(t):
  r = lgh.detect_language_of(t)
  return r.iso_code_639_1.name.lower() if r else "un"


def f_lg(t):
  r = lg.detect_language_of(t)
  return r.iso_code_639_1.name.lower() if r else "un"


texts = [clean(p) for p in posts]
cls = [script(t) for t in texts]
from collections import Counter

print("sample", len(texts), Counter(cls))
for name, f in [("fasttext", f_ft), ("cld2", f_cld), ("lingua_low", f_lg), ("lingua_high", f_lgh)]:
  st = time.perf_counter()
  out = [f(t) for t in texts]
  e = time.perf_counter() - st
  ja_ok = sum(1 for c, o in zip(cls, out) if c == "ja" and o == "ja")
  ja_n = cls.count("ja")
  lat = Counter(o for c, o in zip(cls, out) if c == "latin")
  han = Counter(o for c, o in zip(cls, out) if c == "han")
  print(
    json.dumps(
      {
        "tool": name,
        "us_per_post": round(e / len(texts) * 1e6, 1),
        "kana_posts_labelled_ja": f"{ja_ok}/{ja_n}",
        "latin_top": lat.most_common(6),
        "han_only_top": han.most_common(4),
      }
    )
  )
  globals()["out_" + name] = out
lat_idx = [i for i, c in enumerate(cls) if c == "latin"]
agree = sum(1 for i in lat_idx if out_fasttext[i] == out_cld2[i] == out_lingua_low[i])
print("latin posts where all three agree", agree, "/", len(lat_idx))
short = [i for i in lat_idx if len(texts[i]) <= 20]
print(
  "latin posts <=20 chars",
  len(short),
  "all-three agree",
  sum(1 for i in short if out_fasttext[i] == out_cld2[i] == out_lingua_low[i]),
)
