"""Exercise module startup with the interpreter running census discovery."""

from pathlib import Path
import runpy
import sys
import unittest
from unittest import mock


class CompatibilityTests(unittest.TestCase):
    def test_import_census_and_peak_scripts(self):
        here = Path(__file__).resolve().parent
        scripts = sorted(here.glob("*.py"))
        scripts.extend(here.parent / name for name in (
            "client-footprint-budget.py", "m1-rss-sampler.py", "m1_regions.py", "test_m1_rss_sampler.py"))
        for script in scripts:
            with self.subTest(script=script.name), mock.patch.object(sys, "path", [str(script.parent), *sys.path]):
                runpy.run_path(str(script), run_name="census_import")
