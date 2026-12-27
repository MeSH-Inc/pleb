"""Measure retrieval of physically wrapped words separately from literal PDF text."""

import argparse
from io import BytesIO
import json
from pathlib import Path
import re
import subprocess

from bench.eval_contract import isolated_state_dir, pleb_env, sha256_bytes, sha256_file
from bench.eval_e5.e5c_pdf_fidelity import _single_page_pdf, _tj


def require(condition, detail):
    if not condition:
        raise ValueError(detail)


def writers(lines):
    """Use identical baselines and font metrics in three independent PDF writers."""
    import pymupdf
    from reportlab.pdfgen.canvas import Canvas

    yield "e5", _single_page_pdf([_tj(54, y, text, 11) for y, text in lines])
    buffer = BytesIO()
    pdf = Canvas(buffer, pagesize=(612, 792), invariant=True, pageCompression=1)
    pdf.setFont("Helvetica", 11)
    for y, text in lines:
        pdf.drawString(54, y, text)
    pdf.save()
    yield "reportlab", buffer.getvalue()
    with pymupdf.open() as pdf:
        page = pdf.new_page(width=612, height=792)
        for y, text in lines:
            page.insert_text((54, 792 - y), text, fontsize=11, fontname="helv")
        yield "pymupdf", pdf.tobytes(no_new_id=True, deflate=True)


def layouts():
    # The target is beyond a prefix-only result. Each physical wrap has an
    # inline twin, a literal positive and a genuine compound as controls.
    before = [(705 - 18*i, f"Prior observation {i} concerns unrelated settings.") for i in range(9)]
    after = [(366 - 18*i, f"Later note {i} describes the surrounding pages.") for i in range(9)]
    for left, right in (("algo", "rithm"), ("specifi", "cation")):
        for gap in (13, 16):
            yield "wrap", left, right, gap, before + [
                (480, f"The measured {left}-"), (480 - gap, f"{right} determines the result.")
            ] + after
        for kind, join in (("inline", "-"), ("literal", "")):
            yield kind, left, right, 0, before + [
                (480, f"The measured {left}{join}{right} determines the result.")
            ] + after
    for gap in (13, 16):
        yield "compound", "cost", "effective", gap, before + [
            (480, "The measured cost-"), (480 - gap, "effective method determines the result.")
        ] + after


def inspect(binary, writer, data, kind, left, right, gap):
    query, digest = left + right, sha256_bytes(data)
    case = (writer, query, kind, gap)
    with isolated_state_dir() as state:
        env = dict(pleb_env(state), PLEB_NO_DAEMON="1")

        def cli(*args, source=b""):
            run = subprocess.run([binary, *args, "--json"], input=source, env=env,
                                 capture_output=True, timeout=20)
            require(run.returncode == 0, (case, args, run.stderr[:250]))
            return json.loads(run.stdout)

        def extract(*args):
            result = cli("extract", "-", "--content-type", "application/pdf", *args, source=data)
            require(result["acquired_sha256"] == digest, (case, "source"))
            return result

        whole = extract()
        text = whole["content"]
        marker = re.compile(left + r"(?:-\s*)?" + right)
        require(not whole["truncated"] and whole["content_outcome"] == "complete"
                and len(marker.findall(text)) == 1 and not marker.search(text[:128]),
                (case, "fixture", text[:145]))
        literal = text.count(query)
        found = extract("--find", query)["find_result"]
        require(found["digest"] == digest and found["checked_scope"] == "clean"
                and found["complete"] and found["total_matches"] == literal
                and found["certified_absent"] == (literal == 0), (case, "find", found))
        focused = extract("--focus", query, "--max-bytes", "128")
        excerpt = focused["content"]
        require(len(excerpt.encode()) <= 128, (case, "focus budget"))
        receipt = cli("evidence", "import", "probe", "-", "--content-type", "application/pdf",
                      "--expect-sha256", digest, source=data)
        saved = cli("evidence", "read", receipt["citation"], "--verify-blob")
        require(receipt["acquired_sha256"] == digest and saved["content"] == text
                and receipt["projected_sha256"] == sha256_bytes(text.encode())
                and all(saved["integrity"].values()), (case, "projection"))
        search = cli("evidence", "search", "probe", query)
        hits = search["matches"]
        require(len(hits) == search["total_matches"] <= 1, (case, "one page"))
        if hits:
            hit = hits[0]
            quote = cli("evidence", "read", hit["snippet_citation"], "--verify-blob")
            owner, _, address = hit["snippet_citation"].partition("#")
            suffix = re.fullmatch(r"page:1@(\d+)\.\.(\d+)", address)
            require(suffix and owner == receipt["citation"].partition("#")[0], (case, "snapshot"))
            lo, hi = map(int, suffix.groups())
            raw = text.encode()
            require(0 <= lo < hi <= len(raw) and raw[lo:hi] == quote["content"].encode()
                    and hit["acquired_sha256"] == digest and quote["content"] == hit["snippet"]
                    and all(quote["integrity"].values()),
                    (case, "archived snippet"))
        require(not (state / "daemon.sock").exists(), (case, "daemon"))
        return dict(writer=writer, kind=kind, query=query, gap=gap, source_sha256=digest,
                    projection_sha256=sha256_bytes(text.encode()), literal=bool(literal),
                    focus=bool(marker.search(excerpt)), archive=bool(hits),
                    snippet=bool(hits and marker.search(hits[0]["snippet"])))


def main():
    import pymupdf
    import reportlab

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pleb-bin", type=Path, required=True)
    args = parser.parse_args()
    binary = args.pleb_bin.resolve(strict=True)
    digest = sha256_file(binary)
    cases = [inspect(binary, writer, data, kind, left, right, gap)
             for kind, left, right, gap, lines in layouts()
             for writer, data in writers(lines)]
    require(sha256_file(binary) == digest, "candidate changed")
    require(len({r["source_sha256"] for r in cases}) == len(cases) == 30, "panel membership")
    print(json.dumps(dict(binary_sha256=digest, reportlab=reportlab.Version,
                          pymupdf=pymupdf.__version__, cases=cases), indent=2))


if __name__ == "__main__":
    main()
