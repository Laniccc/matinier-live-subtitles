"""Compare three desktop caption pipelines over the same Japanese audio.

From backend: python -m scripts.compare_desktop_captions cases.json --workspace ID
The UTF-8 manifest is a list of {"wav":"clip.wav","ja":"reference","zh":"reference"}.
Use 16 kHz mono 16-bit PCM WAVs with permission to send them to Bailian.
"""

from __future__ import annotations

import argparse
import asyncio
import getpass
import json
import os
import socket
import statistics
import sys
import time
import unicodedata
import wave
from dataclasses import dataclass, field
from pathlib import Path

import httpx

from app.desktop.auth import CredentialLease, secure_tls_context, valid_workspace
from app.transcription.bailian import BailianConfig, BailianSpeechRecognitionProvider
from app.translation.bailian import BailianLiveTranslateConfig, BailianLiveTranslateProvider


BYTES_PER_SECOND = 32000
CHUNK_BYTES = 3200
ASR_PRICES = {"fun-asr-realtime": 0.00033, "paraformer-realtime-v2": 0.00024}
GROUPS = (
    ("Fun-ASR + LiveTranslate 3.5", "fun-asr-realtime", True),
    ("Fun-ASR + MT Lite", "fun-asr-realtime", False),
    ("Paraformer + MT Lite", "paraformer-realtime-v2", False),
)


class MeteredLiveTranslate(BailianLiveTranslateProvider):
    def __init__(self, *args, **kwargs):
        super().__init__(*args, **kwargs)
        self.usage = {}

    def _handle_server_message(self, message):
        stop = super()._handle_server_message(message)
        event = json.loads(message)
        if event["type"] == "response.done":
            response = event.get("response") or {}
            if response.get("status") not in (None, "completed"):
                raise BenchmarkError("LiveTranslate response incomplete")
            usage = response.get("usage") or {}
            audio = (usage.get("input_tokens_details") or {}).get("audio_tokens")
            output = (usage.get("output_tokens_details") or {}).get("text_tokens", usage.get("output_tokens"))
            if type(audio) is int and type(output) is int:
                self.usage[response.get("id") or event.get("event_id") or len(self.usage)] = (audio, output)
        return stop


class BenchmarkError(Exception):
    pass


@dataclass
class Captions:
    first: float | None = None
    finals: dict[str, str] = field(default_factory=dict)
    final_times: list[float] = field(default_factory=list)

    def observe(self, segment: str, text: str, final: bool, timestamp: float):
        if self.first is None:
            self.first = timestamp
        if final:
            self.finals[segment] = text
            self.final_times.append(timestamp)


def normalize(text):
    return "".join(c for c in unicodedata.normalize("NFKC", text).casefold()
                   if not c.isspace() and not unicodedata.category(c).startswith("P"))


def edit_count(reference, hypothesis):
    row = list(range(len(hypothesis) + 1))
    for index, expected in enumerate(reference, 1):
        previous, row = row, [index]
        for j, observed in enumerate(hypothesis, 1):
            row.append(min(row[j - 1] + 1, previous[j] + 1,
                           previous[j - 1] + (expected != observed)))
    return row[-1]


def load_cases(path):
    items = json.loads(path.read_text(encoding="utf-8-sig"))
    if not isinstance(items, list) or not items:
        raise ValueError("manifest must contain at least one clip")
    for item in items:
        references = {language: item[language] for language in ("ja", "zh")}
        if not all(normalize(text) for text in references.values()):
            raise ValueError("both references must contain text")
        with wave.open(str(path.parent / item["wav"]), "rb") as audio:
            if (audio.getframerate(), audio.getnchannels(), audio.getsampwidth()) != (16000, 1, 2):
                raise ValueError("each clip must be 16 kHz mono 16-bit PCM WAV")
            if not 0 < audio.getnframes() <= 16000 * 180:
                raise ValueError("each clip must be between 0 and 180 seconds")
            yield audio.readframes(audio.getnframes()), references


async def compare_clip(pcm, references, asr_model, live, workspace, credential, http, *, show_text=False):
    source = BailianSpeechRecognitionProvider(
        BailianConfig(None, workspace, language="ja", model=asr_model,
                      heartbeat=asr_model == "fun-asr-realtime"),
        auth_supplier=credential,
    )
    lanes = [source]
    if live:
        lanes.append(MeteredLiveTranslate(
            BailianLiveTranslateConfig(None, workspace, "ja", "zh", manual_commit_seconds=5),
            auth_supplier=credential,
        ))
    original, translated = Captions(), Captions()
    mt_timings = []
    mt_cost = 0.0
    clock = asyncio.get_running_loop().time

    async def translate(segment, text, at):
        nonlocal mt_cost
        response = await http.post("chat/completions", json={
            "model": "qwen-mt-lite",
            "messages": [{"role": "user", "content": text}],
            "translation_options": {"source_lang": "Japanese", "target_lang": "Chinese"},
        })
        response.raise_for_status()
        reply = response.json()
        result = reply["choices"][0]["message"]["content"]
        usage = reply["usage"]
        mt_cost += (usage["prompt_tokens"] * 0.6 + usage["completion_tokens"] * 1.6) / 1e6
        completed = clock() - start
        mt_timings.append(completed - at)
        if result.strip():
            if translated.first is None:
                translated.first = completed
            translated.finals[segment] = result
            translated.final_times.append(completed)

    async def consume(provider, captions):
        async for item in provider.events():
            at = clock() - start
            if item.event_type == "stream_error":
                raise BenchmarkError("provider returned a stream error")
            if item.event_type not in ("partial_result", "final_result") or not item.text or not item.text.strip():
                continue
            final = item.event_type == "final_result"
            segment = item.segment_id or item.provider_event_id
            if final and segment in captions.finals:
                continue
            captions.observe(segment, item.text, final, at)
            if final and captions is original and not live:
                tasks.create_task(translate(segment, item.text, at))

    try:
        async with asyncio.TaskGroup() as tasks:
            for lane in lanes:
                tasks.create_task(lane.start())
        start = clock()
        async with asyncio.TaskGroup() as tasks:
            tasks.create_task(consume(source, original))
            if live:
                tasks.create_task(consume(lanes[1], translated))
            with memoryview(pcm) as audio:
                for offset in range(0, len(audio), CHUNK_BYTES):
                    with audio[offset:offset + CHUNK_BYTES] as chunk:
                        await asyncio.sleep(max(0, start + (offset + len(chunk)) / BYTES_PER_SECOND - clock()))
                        await asyncio.gather(*(lane.send_audio(chunk) for lane in lanes))
            for lane in lanes:
                tasks.create_task(lane.finish_input())
    finally:
        await asyncio.gather(*(lane.aclose() for lane in lanes))
    seconds = len(pcm) / BYTES_PER_SECOND
    asr_cost = seconds * ASR_PRICES[asr_model]
    if live:
        usage = lanes[1].usage.values()
        cost = asr_cost + sum((audio * 40 + output * 100) / 1e6 for audio, output in usage) if usage else None
    else:
        cost = asr_cost + mt_cost

    def measure(language, captions, order):
        reference = normalize(references[language])
        text = "".join(captions.finals.get(segment, "") for segment in order)
        score = {
            "reference_chars": len(reference),
            "character_edits": edit_count(reference, normalize(text)),
            "first_ms": None if captions.first is None else round(1000 * captions.first),
            "tail_ms": round(1000 * (max(captions.final_times) - seconds)) if captions.final_times else None,
            "final_segments": len(captions.finals),
        }
        if show_text:
            score.update(reference=references[language], hypothesis=text)
        return score

    return {
        "audio_seconds": seconds, "cost_cny": cost,
        "source": measure("ja", original, original.finals),
        "translation": measure("zh", translated, translated.finals if live else original.finals),
        "mt_after_asr_ms": [round(1000 * value) for value in mt_timings],
    }


def summarize(rows):
    def timing(values):
        return round(statistics.median(values)) if values else None

    def lane(name):
        scores = [row[name] for row in rows]
        return {
            "cer_pct": round(100 * sum(s["character_edits"] for s in scores) /
                             sum(s["reference_chars"] for s in scores), 2),
            "median_first_ms": timing([s["first_ms"] for s in scores if s["first_ms"] is not None]),
            "median_tail_ms": timing([s["tail_ms"] for s in scores if s["tail_ms"] is not None]),
            "clips_without_finals": sum(score["final_segments"] == 0 for score in scores),
        }

    seconds = sum(row["audio_seconds"] for row in rows)
    costs = [row["cost_cny"] for row in rows]
    return {
        "clips": len(rows), "audio_seconds": seconds,
        "source": lane("source"), "translation": lane("translation"),
        "median_mt_after_asr_ms": timing([value for row in rows for value in row["mt_after_asr_ms"]]),
        "cost_cny_per_audio_hour": round(3600 * sum(costs) / seconds, 4)
        if all(cost is not None for cost in costs) else None,
    }


async def benchmark(args, cases):
    host = f"{args.workspace}.cn-beijing.maas.aliyuncs.com"
    key = os.environ.get("DASHSCOPE_API_KEY") or getpass.getpass("Bailian API key: ")
    if not key.strip():
        raise BenchmarkError("API key required")

    async def credential(_purpose):
        return CredentialLease(bytearray(key, "utf-8"), deadline=time.monotonic() + 5)

    async with httpx.AsyncClient(
        base_url=f"https://{host}/compatible-mode/v1/", headers={"Authorization": "Bearer " + key},
        follow_redirects=False, trust_env=False, timeout=15, verify=secure_tls_context(),
    ) as http:
        for name, model, live in GROUPS:
            try:
                rows = []
                for pcm, references in cases:
                    async with asyncio.timeout(len(pcm) / BYTES_PER_SECOND + 65):
                        rows.append(await compare_clip(pcm, references, model, live, args.workspace,
                                                       credential, http, show_text=args.show_text))
                result = {"configuration": name, **summarize(rows)}
                if args.show_text:
                    result["clip_details"] = rows
                print(json.dumps(result, ensure_ascii=True), flush=True)
            except Exception as error:
                failures = error.exceptions if isinstance(error, ExceptionGroup) else (error,)
                print(json.dumps({"configuration": name, "errors": [
                    {"category": type(item).__name__,
                     "http_status": item.response.status_code if isinstance(item, httpx.HTTPStatusError) else None}
                    for item in failures
                ]}), flush=True)
                args.failed = True


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("manifest", type=Path)
    parser.add_argument("--workspace", required=True)
    parser.add_argument("--preflight-only", action="store_true")
    parser.add_argument("--show-text", action="store_true", help="include reference and output captions")
    args = parser.parse_args()
    if not valid_workspace(args.workspace):
        parser.error("invalid workspace ID")
    try:
        cases = list(load_cases(args.manifest))
        if args.preflight_only:
            print(json.dumps({"clips": len(cases), "audio_seconds": sum(len(pcm) for pcm, _ in cases) / BYTES_PER_SECOND}))
            return 0
        socket.getaddrinfo(f"{args.workspace}.cn-beijing.maas.aliyuncs.com", 443)
        args.failed = False
        asyncio.run(benchmark(args, cases))
        return int(args.failed)
    except (OSError, ValueError, KeyError, wave.Error, BenchmarkError) as error:
        print(f"Benchmark unavailable: {type(error).__name__}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
