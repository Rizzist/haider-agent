from __future__ import annotations

import json
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest
from unittest import mock

import tool_discovery_measure as measure
from turnperf_support import PROVIDER_ID, ProofError


class MeasuredRunReached(Exception):
    """Stop at the measured workflow without simulating its eight turns."""


class DiscoveryMeasurementSetupTests(unittest.TestCase):
    def invoke(self, directory, refresh, profile_name=None):
        root = Path(directory)
        profile = mock.Mock(root=root, workspace=root / "workspace", env={})
        provider = mock.Mock(url="http://127.0.0.1:1/v1")
        commands = []

        def command(argv, *, timeout):
            commands.append(argv)
            if argv[0] == "models":
                self.assertEqual(argv, ["models", "--refresh", PROVIDER_ID, "--json"])
                self.assertEqual(timeout, 60)
                return refresh
            self.assertEqual(profile.env.get("HAIDER_TOOL_PROFILE"), profile_name)
            if len(commands) == 1:
                raise AssertionError("measured run started before catalog refresh")
            raise MeasuredRunReached

        profile.command.side_effect = command
        self.addCleanup(lambda: self.assertTrue(profile.dispose.called))
        with mock.patch.object(measure, "Provider") as factory, mock.patch.object(
            measure, "ThrowawayProfile", return_value=profile
        ):
            factory.return_value.__enter__.return_value = provider
            measure.case(root / "bin", root / "output", profile_name, mock.Mock())

    @staticmethod
    def refresh_result(provider=None, *, returncode=0, stdout=None):
        if provider is None:
            provider = {
                "provider": PROVIDER_ID,
                "inventory": {"state": "fetched"},
                "availability": "available",
            }
        return SimpleNamespace(
            returncode=returncode,
            stdout=json.dumps({"providers": [provider]}) if stdout is None else stdout,
            stderr="catalog diagnostics\n",
        )

    def test_both_profiles_refresh_catalog_before_the_measured_workflow(self):
        for profile_name in (None, "coding"):
            with self.subTest(profile=profile_name), tempfile.TemporaryDirectory() as directory:
                result = self.refresh_result()
                with self.assertRaises(MeasuredRunReached):
                    self.invoke(directory, result, profile_name)
                output = Path(directory) / "output"
                self.assertEqual((output / "models.stdout").read_text(), result.stdout)
                self.assertEqual((output / "models.stderr").read_text(), result.stderr)

    def test_refresh_requires_an_available_fetched_catalog_for_the_target_provider(self):
        results = [
            self.refresh_result(stdout="not JSON"),
            self.refresh_result(stdout='{"providers": []}'),
            self.refresh_result(stdout='{"providers": {}}'),
            self.refresh_result({"provider": "another-provider", "inventory": {"state": "fetched"}, "availability": "available"}),
            self.refresh_result({"provider": PROVIDER_ID, "inventory": {"state": "unknown"}, "availability": "available"}),
            self.refresh_result({"provider": PROVIDER_ID, "inventory": {"state": "fetched"}, "availability": "unavailable"}),
        ]
        for result in results:
            with self.subTest(stdout=result.stdout), tempfile.TemporaryDirectory() as directory:
                with self.assertRaises(ProofError):
                    self.invoke(directory, result)
                self.assertEqual((Path(directory) / "output/models.stdout").read_text(), result.stdout)

    def test_failed_refresh_stops_before_run_and_preserves_diagnostics(self):
        with tempfile.TemporaryDirectory() as directory:
            result = self.refresh_result(returncode=1)
            with self.assertRaises(ProofError):
                self.invoke(directory, result)
            output = Path(directory) / "output"
            self.assertEqual((output / "models.stdout").read_text(), result.stdout)
            self.assertEqual((output / "models.stderr").read_text(), result.stderr)
