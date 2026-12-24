"""Home Assistant's side of a conversation, with the library that it uses itself.

It follows what Home Assistant does in components/wyoming/assist_satellite.py: a run only gets
sound while it goes on, and a new one can't replace one that hasn't ended.
"""

import asyncio
import sys

from wyoming.asr import Transcribe, Transcript
from wyoming.audio import AudioChunk, AudioStart, AudioStop
from wyoming.client import AsyncTcpClient
from wyoming.error import Error
from wyoming.info import Describe, Info
from wyoming.ping import Ping, Pong
from wyoming.pipeline import PipelineStage, RunPipeline
from wyoming.satellite import RunSatellite
from wyoming.snd import Played
from wyoming.timer import TimerFinished
from wyoming.vad import VoiceStopped
from wyoming.wake import Detect, Detection


async def expect(client, kind):
    """The next event of this kind. Only sound and answers to pings may come before it."""
    while True:
        event = await asyncio.wait_for(client.read_event(), 10)
        assert event is not None, f"hung up instead of {kind.__name__}"
        if kind.is_type(event.type):
            return kind.from_event(event)
        others = (AudioChunk, AudioStop, Pong)
        assert any(other.is_type(event.type) for other in others), event.type


async def ping(client):
    """Home Assistant does this all the time. If it stops, the speaker takes it for gone."""
    while True:
        await client.write_event(Ping(text="still there?").event())
        await asyncio.sleep(0.2)


async def run(client, stage):
    pipeline = await expect(client, RunPipeline)
    assert pipeline.start_stage == stage, pipeline
    assert pipeline.end_stage == PipelineStage.TTS and not pipeline.restart_on_end
    start = await expect(client, AudioStart)
    assert (start.rate, start.width, start.channels) == (16000, 2, 1), start


async def hear(client):
    chunk = await expect(client, AudioChunk)
    assert (chunk.rate, chunk.width, chunk.channels) == (16000, 2, 1), chunk
    assert chunk.samples > 0


async def say(client, seconds):
    await client.write_event(AudioStart(rate=22050, width=2, channels=1, timestamp=0).event())
    for _ in range(int(seconds * 22050 / 1024)):
        sound = b"\x10\x20" * 1024
        await client.write_event(
            AudioChunk(rate=22050, width=2, channels=1, audio=sound).event()
        )
    await client.write_event(AudioStop().event())


async def main(port):
    # Setting it up: Home Assistant asks what is here, and hangs up.
    async with AsyncTcpClient("127.0.0.1", port) as client:
        await client.write_event(Describe().event())
        info = await expect(client, Info)
        assert info.satellite is not None and info.satellite.installed, info
        assert info.satellite.name == "Kitchen", info

    async with AsyncTcpClient("127.0.0.1", port) as client:
        await client.write_event(RunSatellite().event())
        await client.write_event(Describe().event())
        # Its answer and the first run may come in any order.
        seen = set()
        while seen != {"info", "run-pipeline", "audio-start"}:
            event = await asyncio.wait_for(client.read_event(), 10)
            seen.add(event.type)
        await client.write_event(Detect().event())
        await hear(client)
        await client.write_event(Ping(text="there?").event())
        assert (await expect(client, Pong)).text == "there?"
        pings = asyncio.create_task(ping(client))

        # A question and its answer.
        await client.write_event(Detection(name="okay_nabu", timestamp=1).event())
        await client.write_event(Transcribe(language="en").event())
        await hear(client)
        await client.write_event(VoiceStopped(timestamp=2).event())
        await client.write_event(Transcript(text="what time is it").event())
        await say(client, 1)
        await expect(client, Played)
        await run(client, PipelineStage.WAKE)

        # Somebody changes the settings of the assistant, so the run ends without a word. The speaker
        # begins a new one by itself.
        await client.write_event(Detect().event())
        await run(client, PipelineStage.WAKE)

        # An announcement while it waits for the wake word, and a timer.
        await client.write_event(Detect().event())
        await say(client, 0.5)
        await expect(client, Played)
        await run(client, PipelineStage.WAKE)
        await client.write_event(Detect().event())
        await client.write_event(TimerFinished(id="tea").event())

        # Something goes wrong. A moment later, it tries again.
        await client.write_event(Detection(name="okay_nabu").event())
        await client.write_event(Error(text="No text", code="stt-no-text-recognized").event())
        await run(client, PipelineStage.WAKE)
        await client.write_event(Detect().event())
        await hear(client)
        pings.cancel()
    print("done", flush=True)


asyncio.run(main(int(sys.argv[1])))
