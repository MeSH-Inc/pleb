"""The judge requires the paired original statements, not just a warning."""
from hashlib import sha256
import unittest

from peer_claims import FixtureHTTPServer, PAIRS, install, judge


class PeerClaimTests(unittest.TestCase):
    def test_ranges_distinguish_characters_from_bytes_and_include_the_crawl_seed(self):
        with FixtureHTTPServer([]) as server:
            for pair in PAIRS:
                install(server, pair, False)
                pages = [{}]
                spans = [None]
                for path, heading, claim in zip(("/manual/81", "/manual/13"), pair.sections, (pair.left, pair.right)):
                    prefix = f"## {heading}\n\nRésumé. "
                    content = prefix + claim
                    spans.append([len(prefix.encode()), len(content.encode())])
                    pages.append(dict(url=server.base_url + path, content=content, status_code=200,
                                      content_outcome="complete", focus_outcome="ranked",
                                      acquired_sha256=sha256(server.routes[path]["body"]).hexdigest()))
                pages[0] = dict(url=server.base_url + "/manual")
                if pair.kind:
                    for i, peer in ((1, 2), (2, 1)):
                        pages[i]["claim_conflict"] = dict(kind=pair.kind, peer_index=peer, span=spans[i], peer_span=spans[peer])
                with self.subTest(pair=pair.name):
                    self.assertTrue(judge(pair, pages, server, 1))
                    wrong = dict(kind=pair.kind or "condition", peer_index=2, span=spans[1], peer_span=spans[2])
                    for change in (dict(peer_index=1), dict(span=[n-2 for n in spans[1]]),
                                   dict(peer_span=[0, 1]), dict(kind="unknown")):
                        modified = [pages[0], dict(pages[1], claim_conflict=dict(wrong, **change)), pages[2]]
                        self.assertFalse(judge(pair, modified, server, 1))
                    for change in (dict(acquired_sha256="0"*64), dict(truncated=True), dict(content=""),
                                   dict(focus_outcome="edition_conflict")):
                        self.assertFalse(judge(pair, [*pages[:2], dict(pages[2], **change)], server, 1))
