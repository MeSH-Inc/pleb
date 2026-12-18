"""A plausible answer on the wrong page must never pass the discovery judge."""
import hashlib
import unittest

from discovery import CASES, FixtureHTTPServer, install_routes, supported_page


class DiscoveryTests(unittest.TestCase):
    def test_only_complete_current_passage_from_the_expected_source_counts(self):
        with FixtureHTTPServer([]) as server:
            for case in CASES:
                install_routes(server, case, False)
                path = "/manual/" + case.target
                url = server.base_url + path
                digest = hashlib.sha256(server.routes[path]["body"]).hexdigest()
                article = "# " + case.title + "\n\n" + case.passage
                page = dict(url=url, final_url=url, content=article, acquired_sha256=digest,
                            status_code=200, content_outcome="complete")
                self.assertTrue(supported_page(page, case, server))
                mirror = server.base_url + "/manual-notes/copy"
                for change in (dict(final_url=mirror), dict(url=mirror, final_url=mirror),
                               dict(acquired_sha256="0" * 64), dict(status_code=404),
                               dict(content_outcome="incomplete_shell"),
                               dict(content=case.title, snippet=case.passage),
                               dict(content=article.replace(case.title, "Older edition")),
                               dict(content=article.rsplit(".", 2)[0] + ".")):
                    with self.subTest(task=case.name, change=change):
                        self.assertFalse(supported_page(dict(page, **change), case, server))
