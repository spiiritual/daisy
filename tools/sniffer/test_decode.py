import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import decode  # noqa: E402

H = bytes.fromhex


def io(data, dir="in", handle="0x1", pipe=r"\\.\pipe\p", t=1.0):
    return {"ev": "io", "t": t, "pid": 1, "handle": handle, "pipe": pipe, "dir": dir, "data": data}


class DecodePb(unittest.TestCase):
    def test_decode_pb_nested(self):
        self.assertEqual(
            decode.decode_pb(H("089601120 41a026869".replace(" ", ""))),
            [(1, 0, 150), (2, 2, [(3, 2, b"hi")])],
        )

    def test_decode_pb_rejects_garbage(self):
        self.assertIsNone(decode.decode_pb(b"\xff\xff\xff"))


class Frames(unittest.TestCase):
    def test_split_be32(self):
        data = H("00000002aabb00000001cc")
        self.assertEqual(decode.split_frames(data, "be32"), [b"\xaa\xbb", b"\xcc"])
        self.assertIsNone(decode.split_frames(data, "le32"))

    def test_reassembles_split_frames(self):
        s = decode.streams([io("0000000308"), io("9601")])
        (data,) = s.values()
        self.assertEqual(data, H("00000003089601"))
        self.assertEqual(decode.guess_scheme(data), "be32")
        (frame,) = decode.split_frames(data, "be32")
        self.assertEqual(decode.decode_pb(frame), [(1, 0, 150)])

    def test_streams_separate_directions(self):
        s = decode.streams([io("01", dir="in"), io("02", dir="out")])
        self.assertEqual(len(s), 2)


if __name__ == "__main__":
    unittest.main()
