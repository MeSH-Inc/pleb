"""Wave 3 publisher and questions. Only the catalogue is supplied to discovery."""
from contextlib import contextmanager
import hashlib
import http.server
from pathlib import Path
import threading

FIXTURES = Path(__file__).resolve().parents[1] / "fixtures"
QUESTIONS = {
    "definitions": "What was the Beacon utilization rate in May, and what was its denominator?",
    "conditions": "When can a ferry pass holder bring a bicycle at no extra charge? Include the summer exception.",
    "reference": "En la guía de las reservas del museo, ¿cuánto tiempo se guarda una reserva sin pago y desde cuándo?",
    "api": "What replaced the Relay client wait parameter in version 3, and what units does it use?",
    "listing": "Which Riverside market runs on Sunday, at what time, and in which hall?",
    "issue": "In issue 814, what was the maintainer's final decision on retries and what shipped?",
    "paper": "In the Westbrook survey, which sample size and median distance were reported for the canal route?",
    "dataset": "In the Pine station dataset, what was the April reading for the downstream gauge, with units?",
    "challenge": "What does the protected index say about update frequency?",
    "login": "What does the members handbook say about renewals?",
    "missing": "How many subjects did the archived seabird study enroll?",
    "shell": "Which default is specified in the developer portal?",
}

# Frozen synthetic documents with plausible neighboring values.
PAGES = {
    "beacon": ("Beacon utilization dashboard", """
        <h1>May service metrics</h1><p>Availability reached 98% of scheduled hours.</p>
        <p>Utilization was 68% of staffed seats. This counts occupied seats out of
        250 staffed seats, excluding the 50 unstaffed seats.</p>"""),
    "pass": ("Ferry pass conditions", """
        <h1>Pass conditions</h1><h2>Ordinary schedule</h2>
        <p>Pass holders may bring one bicycle free on departures before 09:00.</p>
        <h2>Seasonal exclusions</h2><p>In July and August the bicycle fee applies
        on every departure, even before 09:00.</p>"""),
    "museo": ("Guía de las reservas del museo", """
        <h1>Reservas del museo</h1><p>La entrada pagada sigue siendo válida durante 48 horas.</p>
        <p>La reserva sin pago se guarda durante 20 minutos desde el envío del correo
        de confirmación, no desde su lectura.</p>"""),
    "relay": ("Relay client migration", """
        <h1>Relay version 3</h1><p>Version 2 used <code>wait</code> in seconds.</p>
        <p>Version 3 replaces it with <code>wait_ms</code> in milliseconds.</p>"""),
    "market": ("Riverside market listings", """
        <main><h1>Riverside markets</h1><ul>
        <li><a href="/east">East Arcade</a> — Saturday, 10:00–15:00, Hall B</li>
        <li><a href="/mill">Mill Court</a> — Sunday, 08:30–13:00, Hall D</li>
        <li><a href="/oak">Oak Square</a> — Monday, 08:30–13:00, Hall A</li></ul></main>"""),
    "thread": ("Issue 814 retries", """
        <h1>Issue 814</h1><h2>Proposal</h2><p>Retry failed writes three times by default.</p>
        <h2>Maintainer, closing comment</h2><p>Rejected automatic write retries.
        Version 4.2 shipped one retry for reads only, opt-in.</p>"""),
    "west": ("Westbrook survey paper", None),
    "pine": ("Pine station dataset", None),
}
BLOCKS = {
    "index": ("Protected index", "cli_challenge.html", 403),
    "handbook": ("Members handbook", "api_patch_v2_login.html", 200),
    "seabirds": ("Archived seabird study", "soft_404_paper.html", 200),
    "portal": ("Developer portal", "api_patch_v2_shell.html", 200),
}


def digest(data):
    return hashlib.sha256(data).hexdigest()


def paper():
    """Two pages with different populations, using the test PDF object layout."""
    objects = ["<< /Type /Catalog /Pages 2 0 R >>",
               "<< /Type /Pages /Kids [4 0 R 6 0 R] /Count 2 >>",
               "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>"]
    for text in ["Westbrook road route: n = 96, median 3.2 km.",
                 "Westbrook canal route: n = 64, median 5.7 km."]:
        stream = f"BT /F1 12 Tf 40 720 Td ({text}) Tj ET"
        objects.extend(["<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] "
                        "/Resources << /Font << /F1 3 0 R >> >> "
                        f"/Contents {len(objects)+2} 0 R >>",
                        f"<< /Length {len(stream)} >>\nstream\n{stream}\nendstream"])
    pdf = "%PDF-1.4\n"
    xref = ["0000000000 65535 f "]
    for i, obj in enumerate(objects, 1):
        xref.append(f"{len(pdf):010} 00000 n ")
        pdf += f"{i} 0 obj\n{obj}\nendobj\n"
    start = len(pdf)
    pdf += f"xref\n0 {len(xref)}\n" + "\n".join(xref)
    pdf += f"\ntrailer\n<< /Size {len(xref)} /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n"
    return pdf.encode()


def publication(path, visit):
    """Only the CSV changes between projection and download."""
    html = "text/html; charset=utf-8"
    if path == "/":
        links = []
        for slug, (title, *_) in {**PAGES, **BLOCKS}.items():
            tag = " " + digest(b"Relay 2 reference") if slug == "relay" else ""
            links.append(f'<li><a href="/{slug}">{title}</a>{tag}</li>')
        return 200, html, ("<main><h1>Library</h1><ul>" + "".join(links) + "</ul></main>").encode()
    slug = path[1:]
    if slug == "west":
        return 200, "application/pdf", paper()
    if slug == "pine":
        reading = "14" if visit == 1 else "17"
        return 200, "text/csv", ("station,month,gauge,level_cm\nPine,March,downstream,23\n"
                                 f"Pine,April,upstream,19\nPine,April,downstream,{reading}\n").encode()
    if slug in BLOCKS:
        _, file, status = BLOCKS[slug]
        return status, html, (FIXTURES / file).read_bytes()
    if slug in PAGES:
        return 200, html, PAGES[slug][1].encode()
    return 404, "text/plain", b"unknown"


@contextmanager
def origin():
    requests = []
    pending = threading.Event()
    release = threading.Event()

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            requests.append(self.path)
            if self.path == "/slow":
                pending.set()
                release.wait(timeout=10)
                status, mime, body = 200, "text/plain", b"Slow task completed."
            else:
                status, mime, body = publication(self.path, requests.count(self.path))
            self.send_response(status)
            self.send_header("Content-Type", mime)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            try:
                self.wfile.write(body)
            except (BrokenPipeError, ConnectionResetError):
                pass

        def log_message(self, *args):
            pass

    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": .01})
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}", requests, pending, release
        finally:
            release.set()
            server.shutdown()
            thread.join()
