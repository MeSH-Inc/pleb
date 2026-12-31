// A page as HTML, with each open shadow root as a <template shadowrootmode="open"> in its host. Browsers leave
// those out of outerHTML. The CEF renderer and the CDP transport both use this.

function __plebExceedsBytes(text, maxBytes) {
  if (!text) return false;
  if (text.length > maxBytes) return true;
  if (text.length * 3 <= maxBytes) return false;
  var bytes = 0;
  for (var i = 0; i < text.length; i++) {
    var c = text.charCodeAt(i);
    if (c < 0x80) bytes += 1;
    else if (c < 0x800) bytes += 2;
    else if (c >= 0xD800 && c <= 0xDBFF && i + 1 < text.length &&
             text.charCodeAt(i + 1) >= 0xDC00 && text.charCodeAt(i + 1) <= 0xDFFF) { bytes += 4; i++; }
    else bytes += 3;
    if (bytes > maxBytes) return true;
  }
  return false;
}

function __plebHasOpenShadow(root) {
  if (!root || typeof document.createTreeWalker !== "function" || typeof NodeFilter === "undefined") return false;
  try {
    var walker = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT);
    for (var node = walker.currentNode; node; node = walker.nextNode()) {
      if (node.shadowRoot) return true;
    }
  } catch (_) {}
  return false;
}

// Null if it is more than that many bytes.
function __plebSerializeWithShadow(root, maxBytes) {
  var VOID = { AREA: 1, BASE: 1, BR: 1, COL: 1, EMBED: 1, HR: 1, IMG: 1, INPUT: 1, LINK: 1, META: 1, PARAM: 1, SOURCE: 1, TRACK: 1, WBR: 1 };
  var RAW = { SCRIPT: 1, STYLE: 1, XMP: 1, IFRAME: 1, NOEMBED: 1, NOFRAMES: 1, PLAINTEXT: 1, TEXTAREA: 1, TITLE: 1 };
  var MAX_ROOTS = 512, MAX_DEPTH = 12;
  var chunks = [], length = 0, roots = 0, tooLarge = false;

  function escapeText(s) { return String(s).replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;"); }
  function escapeAttribute(s) { return escapeText(s).replace(/"/g, "&quot;"); }

  function push(s) {
    if (tooLarge || !s) return;
    length += s.length;
    if (length > maxBytes) { tooLarge = true; return; }
    chunks.push(s);
  }

  function writeChildren(parent, depth) {
    for (var child = parent.firstChild; child && !tooLarge; child = child.nextSibling) write(child, depth);
  }

  function write(node, depth) {
    if (node.nodeType === 3) {
      var parent = node.parentElement && node.parentElement.tagName;
      var text = node.nodeValue || "";
      push(parent && RAW[parent.toUpperCase()] ? text : escapeText(text));
      return;
    }
    if (node.nodeType !== 1) return;
    var name = (node.tagName || "").toUpperCase();
    // The styles of a shadow root are not for the rest of the page.
    if (!name || (name === "STYLE" && depth > 0)) return;
    var tag = name.toLowerCase();
    var open = "<" + tag;
    var attributes = node.attributes || [];
    for (var i = 0; i < attributes.length; i++) {
      open += " " + attributes[i].name + '="' + escapeAttribute(attributes[i].value) + '"';
    }
    push(open + ">");
    if (VOID[name]) return;
    if (name === "TEMPLATE" && node.content) {
      writeChildren(node.content, depth);
    } else {
      if (node.shadowRoot && roots < MAX_ROOTS && depth < MAX_DEPTH) {
        roots++;
        push('<template shadowrootmode="open">');
        writeChildren(node.shadowRoot, depth + 1);
        push("</template>");
      }
      writeChildren(node, depth);
    }
    push("</" + tag + ">");
  }

  write(root, 0);
  if (tooLarge) return null;
  var html = chunks.join("");
  return __plebExceedsBytes(html, maxBytes) ? null : html;
}
