#!/usr/bin/env python3
"""Sample topical kind 1 events without printing or writing event text."""

import itertools
import json
import random
import subprocess
import sys
from pathlib import Path
import unicodedata

TOPICS = {
  "鉄道": ("電車", "新幹線", "鉄道"),
  "散歩": ("散歩", "ウォーキング"),
  "温泉": ("風呂", "温泉", "銭湯"),
  "気温": ("寒い", "寒すぎ", "気温"),
  "昼ごはん": ("昼ご飯", "昼飯", "ランチ"),
  "晩ごはん": ("夕飯", "夕食", "晩飯", "晩ごはん"),
  "コーヒー": ("コーヒー", "珈琲"),
  "ゲーム": ("ゲーム", "ゲーミング"),
  "アニメ": ("アニメ",),
  "仕事": ("出勤", "仕事", "退勤", "勤務"),
  "プログラミング": ("プログラミング", "コードを書", "rust", "github"),
  "旅行": ("旅行", "旅先", "観光"),
  "寿司": ("寿司", "すし", "🍣"),
  "ビール": ("ビール", "🍺"),
  "ラーメン": ("ラーメン", "🍜"),
  "睡眠": ("眠い", "寝不足", "寝落ち"),
  "体調": ("体調", "風邪", "頭痛"),
  "猫": ("猫", "ねこ", "🐈"),
  "犬": ("犬", "ワンコ", "🐕"),
  "自転車": ("自転車", "ロードバイク"),
  "配信": ("生放送", "配信"),
  "雪": ("積雪", "雪が", "雪降"),
  "年末": ("年末", "大晦日"),
  "読書": ("読書", "本を読", "小説"),
  "音楽": ("音楽", "ライブ", "演奏"),
  "写真": ("写真", "撮影"),
  "ホットコーヒー": ("アイスコーヒー", "エスプレッソ", "カフェオレ"),
  "ビットコイン": ("ビットコイン", "bitcoin", "サトシ"),
  "リレー": ("nostr", "やぶみ", "リレー"),
  "買い物": ("買い物", "買った", "購入"),
  "布団": ("布団", "ふとん"),
  "作り置き": ("作り置", "作りおき"),
  "病院": ("通院", "病院", "診察"),
}


def main():
  src, dst = map(Path, sys.argv[1:])
  rng = random.Random(823)
  eligible = []
  with subprocess.Popen(["zstd", "-dc", str(src)], stdout=subprocess.PIPE) as proc:
    for line in proc.stdout:
      event = json.loads(line)
      body = unicodedata.normalize("NFKC", event["content"]).lower()
      if event["kind"] != 1 or not 24 <= len(body) <= 500:
        continue
      concepts = [tag for tag, aliases in TOPICS.items() if any(alias in body for alias in aliases)]
      if len(concepts) >= 2:
        eligible.append((event["id"], concepts))
    if proc.wait() != 0:
      raise RuntimeError("corpus decompression failed")
  rng.shuffle(eligible)
  used = set()
  rows = []
  for event_id, concepts in eligible:
    pairs = list(itertools.combinations(concepts, 2))
    rng.shuffle(pairs)
    for pair in pairs:
      query = " ".join(pair)
      if query in used:
        continue
      used.add(query)
      rows.append({"id": event_id, "q": query})
      break
    if len(rows) == 20:
      break
  if len(rows) != 20:
    raise RuntimeError("insufficient eligible events")
  with dst.open("w", encoding="utf-8") as out:
    json.dump(rows, out, ensure_ascii=False, indent=2)
    out.write("\n")


if __name__ == "__main__":
  main()
