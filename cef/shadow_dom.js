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

// What the browser makes of the styles of an element, as far as they may hide it. Whether they do is for
// `src/extract/dom/metrics.rs` to say. Empty for what is not drawn at all, such as an element without a slot.
function __plebHidingStyle(node) {
  var css = "";
  try {
    var style = getComputedStyle(node);
    if (!style.display) return css;
    if (style.display === "none") return "display:none";
    // Many components are invisible until they are ready, and so is all in them.
    if (style.visibility !== "visible" && !node.shadowRoot) {
      var around = node.assignedSlot || node.parentElement || node.getRootNode().host;
      if (getComputedStyle(around).visibility === "visible") css += "visibility:hidden;";
    }
    // The rest is about its box.
    if (style.display === "contents") return css;
    if (style.position === "absolute" || style.position === "fixed") {
      if (style.clip !== "auto") css += "clip:" + style.clip + ";";
      if (parseFloat(style.left) < 0 || parseFloat(style.top) < 0) {
        css += "position:absolute;left:" + style.left + ";top:" + style.top + ";";
      }
    }
    if (style.clipPath !== "none") css += "clip-path:" + style.clipPath + ";";
    // Of an SVG, in closed <details> or in a window without a size, these say nothing.
    if (typeof node.offsetHeight === "number" && document.documentElement.clientWidth > 0 && node.checkVisibility()) {
      if (style.overflowY === "hidden" && node.clientHeight === 0 && node.scrollHeight > 0) {
        css += "overflow:hidden;height:0;";
      }
      if (style.overflowX === "hidden" && node.clientWidth === 0 && node.scrollWidth > 0) {
        css += "overflow:hidden;width:0;";
      }
    }
    // An animation may be about to show it.
    if ((style.opacity === "0" || style.transform !== "none") && !node.shadowRoot && !node.getAnimations().length) {
      css += "opacity:" + style.opacity + ";transform:" + style.transform + ";";
    }
  } catch (_) {}
  return css;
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

  function writeChildren(parent, depth, settled) {
    for (var child = parent.firstChild; child && !tooLarge; child = child.nextSibling) write(child, depth, settled);
  }

  // Settled is what is in a hidden element, or in an SVG.
  function write(node, depth, settled) {
    if (node.nodeType === 3) {
      var parent = node.parentElement && node.parentElement.tagName;
      var text = node.nodeValue || "";
      push(parent && RAW[parent.toUpperCase()] ? text : escapeText(text));
      return;
    }
    if (node.nodeType !== 1) return;
    var name = (node.tagName || "").toUpperCase();
    // The styles of a shadow root are not for the rest of the page. What they do is in the `style` of the elements.
    if (!name || (name === "STYLE" && depth > 0)) return;
    var hiding = !settled && (depth > 0 || node.shadowRoot || node.assignedSlot) ? __plebHidingStyle(node) : "";
    settled = settled || /^(display|visibility)/.test(hiding) || name === "SVG";
    var tag = name.toLowerCase();
    var open = "<" + tag;
    var attributes = node.attributes || [];
    for (var i = 0; i < attributes.length; i++) {
      var value = attributes[i].value;
      if (hiding && attributes[i].name === "style") {
        value += ";" + hiding;
        hiding = "";
      }
      open += " " + attributes[i].name + '="' + escapeAttribute(value) + '"';
    }
    if (hiding) open += ' style="' + escapeAttribute(hiding) + '"';
    push(open + ">");
    if (VOID[name]) return;
    if (name === "TEMPLATE" && node.content) {
      writeChildren(node.content, depth, true);
    } else {
      if (node.shadowRoot && roots < MAX_ROOTS && depth < MAX_DEPTH) {
        roots++;
        push('<template shadowrootmode="open">');
        writeChildren(node.shadowRoot, depth + 1, settled);
        push("</template>");
      }
      writeChildren(node, depth, settled);
    }
    push("</" + tag + ">");
  }

  write(root, 0, false);
  if (tooLarge) return null;
  var html = chunks.join("");
  return __plebExceedsBytes(html, maxBytes) ? null : html;
}
