import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import sniff  # noqa: E402


class Procs(unittest.TestCase):
    def test_lists_processes_without_opening_them(self):
        names = dict(sniff.list_processes())
        self.assertEqual(names[os.getpid()].lower(), "python.exe")

    def test_hold_process_refuses_non_upc(self):
        # Our own process is python.exe, not upc.exe: must refuse even when given its pid directly.
        with self.assertRaises(ValueError):
            sniff.hold_process(os.getpid())


if __name__ == "__main__":
    unittest.main()
