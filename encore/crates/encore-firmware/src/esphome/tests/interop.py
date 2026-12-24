"""Home Assistant's side of a conversation, with the library that it uses itself.

It follows what Home Assistant does in components/esphome/assist_satellite.py.
"""

import asyncio
import sys

from aioesphomeapi import (
    APIClient,
    InvalidEncryptionKeyAPIError,
    MediaPlayerCommand,
    MediaPlayerEntityState,
    MediaPlayerInfo,
    RequiresEncryptionAPIError,
    VoiceAssistantEventType as Event,
    VoiceAssistantFeature as Feature,
    VoiceAssistantTimerEventType as Timer,
)

PORT, WEB, KEY = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3]
ANSWER = f"http://home.example:{WEB}/answer"
CHIME = f"http://home.example:{WEB}/chime"
USE_VAD, USE_WAKE_WORD = 1, 2


def client(key):
    return APIClient(
        "127.0.0.1",
        PORT,
        noise_psk=key,
        expected_name="living-room",
        expected_mac="aabbccddeeff",
    )


async def is_refused(key, why):
    try:
        await client(key).connect(log_errors=False)
    except why:
        return
    raise AssertionError(f"not refused with {why.__name__}")


class HomeAssistant:
    def __init__(self, api):
        self.api = api
        self.starts, self.stops = asyncio.Queue(), asyncio.Queue()
        self.sound, self.finished = asyncio.Queue(), asyncio.Queue()

    async def on_start(self, conversation, flags, settings, phrase):
        assert settings.volume_multiplier == 1.0
        while not self.sound.empty():
            self.sound.get_nowait()
        self.starts.put_nowait(flags)
        return 0

    async def on_stop(self, abort):
        self.stops.put_nowait(abort)

    async def on_audio(self, data, data2=None):
        self.sound.put_nowait(data)

    async def on_finished(self, finished):
        self.finished.put_nowait(finished.success)

    def event(self, what, **details):
        self.api.send_voice_assistant_event(what, details)

    async def run(self, flags):
        assert await asyncio.wait_for(self.starts.get(), 10) == flags
        self.event(Event.VOICE_ASSISTANT_RUN_START)
        if flags & USE_WAKE_WORD:
            self.event(Event.VOICE_ASSISTANT_WAKE_WORD_START)

    async def hear(self):
        sound = await asyncio.wait_for(self.sound.get(), 10)
        assert len(sound) > 0 and len(sound) % 2 == 0


async def main():
    await is_refused(None, RequiresEncryptionAPIError)
    await is_refused("QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVphYmNkZWY=", InvalidEncryptionKeyAPIError)

    api = client(KEY)
    await api.connect(login=True)
    info = await api.device_info()
    assert info.name == "living-room" and info.friendly_name == "Living Room", info
    assert info.mac_address == "AA:BB:CC:DD:EE:FF", info
    features = info.voice_assistant_feature_flags_compat(api.api_version)
    wanted = Feature.VOICE_ASSISTANT | Feature.API_AUDIO | Feature.TIMERS
    wanted |= Feature.ANNOUNCE | Feature.START_CONVERSATION
    assert features == wanted, features

    entities, _ = await api.list_entities_services()
    (player,) = entities
    assert isinstance(player, MediaPlayerInfo), player
    formats = [(f.format, f.sample_rate, f.num_channels, f.sample_bytes) for f in player.supported_formats]
    assert formats == [("wav", 48000, 1, 2)] * 2, formats
    home = HomeAssistant(api)
    api.subscribe_voice_assistant(
        handle_start=home.on_start,
        handle_stop=home.on_stop,
        handle_audio=home.on_audio,
        handle_announcement_finished=home.on_finished,
    )
    config = await api.get_voice_assistant_configuration(5)
    assert not config.available_wake_words
    # Only now, it wants to know how the player is.
    states = asyncio.Queue()
    api.subscribe_states(states.put_nowait)
    assert isinstance(await asyncio.wait_for(states.get(), 5), MediaPlayerEntityState)

    # A question, and its answer asks something back.
    await home.run(USE_VAD | USE_WAKE_WORD)
    await home.hear()
    home.event(Event.VOICE_ASSISTANT_WAKE_WORD_END, wake_word_phrase="okay_nabu")
    home.event(Event.VOICE_ASSISTANT_STT_START)
    await home.hear()
    home.event(Event.VOICE_ASSISTANT_STT_VAD_END)
    home.event(Event.VOICE_ASSISTANT_STT_END, text="what time is it")
    home.event(Event.VOICE_ASSISTANT_INTENT_END, continue_conversation="1")
    home.event(Event.VOICE_ASSISTANT_TTS_START, text="Which one?")
    home.event(Event.VOICE_ASSISTANT_TTS_END, url=ANSWER)
    home.event(Event.VOICE_ASSISTANT_RUN_END)
    assert await asyncio.wait_for(home.finished.get(), 10)
    await home.run(USE_VAD)
    await home.hear()

    # Nobody has said anything. It tries again.
    home.event(Event.VOICE_ASSISTANT_ERROR, code="stt-no-text-recognized", message="No text")
    home.event(Event.VOICE_ASSISTANT_RUN_END)
    await home.run(USE_VAD | USE_WAKE_WORD)

    # An announcement while it waits for the wake word.
    home.event(Event.VOICE_ASSISTANT_RUN_END)
    done = await api.send_voice_assistant_announcement_await_response(
        ANSWER, 10, "Dinner is ready", preannounce_media_id=CHIME
    )
    assert done.success
    await home.run(USE_VAD | USE_WAKE_WORD)

    # The volume, and a timer.
    while not states.empty():
        states.get_nowait()
    api.media_player_command(player.key, volume=0.25)
    while True:
        state = await asyncio.wait_for(states.get(), 10)
        assert isinstance(state, MediaPlayerEntityState), state
        if abs(state.volume - 0.25) < 0.001:
            break
    api.send_voice_assistant_timer_event(Timer.VOICE_ASSISTANT_TIMER_FINISHED, "tea", "Tea", 60, 0, True)
    api.media_player_command(player.key, command=MediaPlayerCommand.STOP)
    # The run was still waiting for the wake word all the time, and does so again.
    await asyncio.sleep(1)
    while not home.sound.empty():
        home.sound.get_nowait()
    await home.hear()
    assert home.starts.empty() and home.stops.empty(), "it ended a run that it should have left alone"
    await api.disconnect()
    print("done", flush=True)


asyncio.run(main())
