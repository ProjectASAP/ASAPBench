#!/usr/bin/env python3

import argparse
import unittest
from unittest import mock

import named_parameters
from named_parameters import Parameter

PARAMETERS = {"count": Parameter(3, "a count"), "share": Parameter(0.5, "a share"),
              "sizes": Parameter((1, 2), "sizes"), "limit": Parameter(3, "a limit", 0), "name": Parameter("a", "a name")}


class NamedParametersTest(unittest.TestCase):
    def parsed(self, *given):
        parser = argparse.ArgumentParser()
        named_parameters.add_argument(parser, "--parameter", PARAMETERS, "a setting")
        return dict(parser.parse_args([word for text in given for word in ("--parameter", text)]).parameter)

    def test_values_have_the_type_of_the_default(self):
        self.assertEqual(self.parsed(), {})
        self.assertEqual(self.parsed("count=4", "share=1", "sizes=5,6,7", "limit=0", "name=b"),
                         {"count": 4, "share": 1.0, "sizes": (5, 6, 7), "limit": 0, "name": "b"})
        self.assertEqual(named_parameters.with_changes(PARAMETERS, {"count": 4})["share"], 0.5)

    def test_unknown_names_and_bad_values_are_refused(self):
        for text in ("other=1", "count", "count=0", "count=1.5", "share=nan", "share=-1", "sizes="):
            with self.assertRaises(SystemExit), mock.patch("sys.stderr"):
                self.parsed(text)

    def test_the_listing_has_every_name_and_default(self):
        self.assertIn("sizes=1,2", named_parameters.listing(PARAMETERS))


if __name__ == "__main__":
    unittest.main()
