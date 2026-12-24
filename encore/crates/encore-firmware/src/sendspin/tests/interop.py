"""A small server for `interop.rs`, with the library that Music Assistant is built on.

It does what it is told, one JSON object per line on its standard input, and prints what happens
in the same way. The library is strict here: whatever breaks a rule ends the connection.
"""

import asyncio
import json
import logging
import struct
import sys

from aiosendspin.models.types import MediaCommand, PairMethod
from aiosendspin.noise.keys import Identity, generate_psk
from aiosendspin.noise.pairing import PairingAttempt
from aiosendspin.noise.trust_store import InMemoryServerPairingStore
from aiosendspin.server import AudioFormat, ClientGroupChangedEvent, SendspinServer
from aiosendspin.server.roles.metadata.state import Metadata
from PIL import Image

SOUND = AudioFormat(sample_rate=48_000, bit_depth=16, channels=2)
PIECE = 1_200  # 25 ms


def say(event: str, **more: object) -> None:
    print(json.dumps({"event": event} | more, default=str), flush=True)


def say_event(who: str, event: object) -> None:
    say(type(event).__name__, who=who, **vars(event))


class Library:
    def __init__(self) -> None:
        self.server = SendspinServer(
            asyncio.get_running_loop(),
            Identity.generate(),
            "Interop",
            pairing_store=InMemoryServerPairingStore(),
            allow_noncompliant_clients=False,
        )
        self.server.add_event_listener(lambda _, event: say_event("server", event))
        self.clients = []
        self.stream = None
        self.level = 0

    def watch(self, group: object) -> None:
        group.add_event_listener(lambda _, event: say_event("group", event))

    def on_event(self, client: object, event: object) -> None:
        say_event(client.name, event)
        if isinstance(event, ClientGroupChangedEvent):
            self.watch(event.new_group)

    def player(self, which: int) -> object:
        return self.clients[which].role("player@v1")

    # What it can be told.

    async def time(self) -> None:
        say("time", us=self.server.clock.now_us())

    async def connect(self, port: int) -> None:
        url = f"ws://127.0.0.1:{port}/sendspin"
        await self.server.connect_to_client_and_wait(url)
        while (client_id := self.server.get_client_id_for_url(url)) is None:
            await asyncio.sleep(0.01)
        client = self.server.get_client(client_id)
        if client not in self.clients:
            self.clients.append(client)
            client.add_event_listener(self.on_event)
            self.watch(client.group)
        await self.server.approve_unpaired(client_id)
        while self.server.get_client(client_id).role("player@v1") is None:
            await asyncio.sleep(0.01)
        info = client.info
        say("connected", name=client.name, product=info.device_info.product_name)

    async def bring_together(self) -> None:
        await self.clients[0].group.add_client(self.clients[1])
        say("together")

    async def play(self, level: int) -> None:
        group = self.clients[0].group
        metadata = Metadata(
            title="Interop", artist="The Testers", playback_speed=1000, track_progress=0,
            track_duration=60_000,
        )
        group.group_role("metadata").set_metadata(metadata)
        controller = group.group_role("controller")
        controller.set_supported_commands([MediaCommand.PLAY, MediaCommand.PAUSE, MediaCommand.SEEK])
        controller.set_seek_max_ms(60_000)
        await group.group_role("artwork").set_album_artwork(Image.new("RGB", (64, 64), "navy"))
        self.stream = group.start_stream()
        self.level = level
        asyncio.get_running_loop().create_task(self.feed(self.stream))

    async def feed(self, stream: object) -> None:
        said = None
        while not stream.is_stopped:
            level = self.level
            stream.prepare_audio(struct.pack("<h", level) * 2 * PIECE, SOUND)
            start = await stream.commit_audio()
            if level != said:
                said = level
                say("sound", level=level, us=start)
            await stream.sleep_to_limit_buffer(1_000_000)

    async def change(self, level: int) -> None:
        self.level = level

    async def jump(self, level: int) -> None:
        self.level = level
        self.stream.clear()

    async def announce(self, level: int) -> None:
        self.level = level
        # In the middle of a piece, because the library has to take care of that.
        cut = self.server.clock.now_us() + 612_345
        say("cut", done=await self.stream.clear_from(cut))

    async def stop(self) -> None:
        await self.clients[0].group.stop()

    async def volume(self, which: int, volume: int) -> None:
        self.player(which).set_volume(volume)

    async def mute(self, which: int, muted: bool) -> None:
        self.player(which).set_mute(muted)

    async def delay(self, which: int, ms: int) -> None:
        self.player(which).set_output_delay(ms)

    async def pair(self, which: int) -> None:
        client_id = self.clients[which].client_id
        attempt = PairingAttempt(
            PairMethod.PAIRING_PSK, pairing_psk=generate_psk(), client_id=client_id
        )
        try:
            await self.server.initiate_pairing(client_id, attempt)
            say("paired")
        except Exception as error:
            say("not paired", error=type(error).__name__, why=str(error))


async def main() -> None:
    logging.basicConfig(level=logging.INFO, stream=sys.stderr)
    library = Library()
    orders = asyncio.StreamReader()
    protocol = asyncio.StreamReaderProtocol(orders)
    await asyncio.get_running_loop().connect_read_pipe(lambda: protocol, sys.stdin)
    say("ready")
    async for line in orders:
        order = json.loads(line)
        await getattr(library, order.pop("do"))(**order)
    await library.server.close()


asyncio.run(main())
