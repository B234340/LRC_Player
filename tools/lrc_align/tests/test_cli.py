import os
import tempfile
import unittest

from lrc_align.cli import write_with_backup


class WriteWithBackupTest(unittest.TestCase):
    def test_the_first_backup_is_the_original_and_survives_later_runs(self):
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "song.lrc")
            with open(path, "w", encoding="utf-8") as f:
                f.write("[00:01.00]original\n")
            first = write_with_backup(path, "[00:01.00]<00:01.00>a\n")
            self.assertEqual(first, path + ".bak")
            second = write_with_backup(path, "[00:01.00]<00:01.00>b\n")
            self.assertEqual(second, path + ".bak")
            with open(path + ".bak", encoding="utf-8") as f:
                self.assertEqual(f.read(), "[00:01.00]original\n")
            with open(path, encoding="utf-8") as f:
                self.assertEqual(f.read(), "[00:01.00]<00:01.00>b\n")

    def test_a_new_file_has_no_backup(self):
        with tempfile.TemporaryDirectory() as d:
            self.assertIsNone(write_with_backup(os.path.join(d, "new.lrc"), "x\n"))


if __name__ == "__main__":
    unittest.main()
