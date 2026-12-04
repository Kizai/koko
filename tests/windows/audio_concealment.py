"""Exercise AAC concealment in a process that releases the packaged WASAPI DLL on exit."""
import ctypes
from pathlib import Path
import struct
import sys

be = struct.Struct(">I")


def check_missing_unit(folder):
    # Leave a hole in real AAC while WASAPI is still playing. Both the concealed
    # interval and the next decoded packet should reach the endpoint.
    dll = ctypes.CDLL(str(folder/"KoKo.Audio.dll"))
    integer = ctypes.c_int
    output = ctypes.POINTER(integer)
    dll.koko_audio_open.argtypes = [ctypes.c_char_p, integer, integer, ctypes.POINTER(ctypes.c_void_p)]
    dll.koko_audio_push.argtypes = [ctypes.c_void_p, ctypes.c_char_p, integer, integer,
                                    integer, integer, output, output, output]
    dll.koko_audio_close.argtypes = [ctypes.c_void_p]
    with (folder/"39.audio").open("rb") as stream:
        def read_record():
            return stream.read(be.unpack(stream.read(4))[0])
        header = read_record()
        frames = be.unpack(header[11:15])[0]
        duration = frames / 48
        player = ctypes.c_void_p()
        assert dll.koko_audio_open(header[15:], len(header)-15, frames, ctypes.byref(player)) == 0
        try:
            queued, delay, empty = integer(), integer(), integer()
            for i in range(5):
                if i == 4:
                    read_record()
                data = read_record()[5:]
                target = 155 if i == 4 else round(4 * duration)
                before = queued.value
                assert dll.koko_audio_push(player, data, len(data), int(i == 4), target, target,
                                           ctypes.byref(queued), ctypes.byref(delay), ctypes.byref(empty)) == 0
            assert queued.value - before > duration + 2 and empty.value == 0, (before, queued.value)
        finally:
            dll.koko_audio_close(player)


if __name__ == "__main__":
    check_missing_unit(Path(sys.argv[1]))
