//! JavaScript run in the worker's *isolated world* of each page.
//!
//! The isolated world shares the DOM with the page but not its JavaScript globals, so page scripts can
//! neither see nor tamper with the ref table. Refs are stable for an element while it stays in the
//! document; a new document (navigation) starts a new table.
//!
//! Copied byte-for-byte from `lai_core/infrastructure/browser/page_scripts.py`.

pub const WORLD_NAME: &str = r#"lai-browser-manager"#;

/// Shared helpers, installed once per document in the isolated world.
pub const PRELUDE: &str = r#"
(() => {
  if (globalThis.__lai) return;
  const byRef = new Map();
  const refOf = new WeakMap();
  let next = 1;
  const clean = (s, n) => (s || "").replace(/\s+/g, " ").trim().slice(0, n);
  const visible = (el) => {
    if (!el.isConnected) return false;
    const r = el.getBoundingClientRect();
    if (r.width <= 0 || r.height <= 0) return false;
    const st = getComputedStyle(el);
    return st.visibility !== "hidden" && st.display !== "none" && Number(st.opacity) !== 0;
  };
  const formOf = (el) => el.form || el.closest("form");
  const isSubmit = (el) => {
    const tag = el.tagName.toLowerCase();
    const type = (el.getAttribute("type") || "").toLowerCase();
    if (tag === "button") return !!formOf(el) && (type === "" || type === "submit");
    if (tag === "input") return !!formOf(el) && (type === "submit" || type === "image");
    return false;
  };
  const name = (el) => {
    const tag = el.tagName.toLowerCase();
    const label = el.getAttribute("aria-label");
    if (label) return clean(label, 200);
    const by = el.getAttribute("aria-labelledby");
    if (by) {
      const t = by.split(/\s+/).map((id) => document.getElementById(id)).filter(Boolean).map((n) => n.innerText).join(" ");
      if (clean(t, 200)) return clean(t, 200);
    }
    if (el.labels && el.labels.length) {
      const t = Array.from(el.labels).map((l) => l.innerText).join(" ");
      if (clean(t, 200)) return clean(t, 200);
    }
    if (tag === "input") {
      const type = (el.getAttribute("type") || "text").toLowerCase();
      if (["submit", "button", "reset"].includes(type)) return clean(el.value, 200);
      if (type === "image") return clean(el.alt, 200);
    }
    if (tag === "img") return clean(el.alt, 200);
    const t = clean(el.innerText || el.textContent, 200);
    if (t && tag !== "select" && tag !== "textarea") return t;
    return clean(el.getAttribute("placeholder") || el.getAttribute("title") || el.getAttribute("name"), 200);
  };
  const role = (el) => {
    const explicit = el.getAttribute("role");
    if (explicit) return clean(explicit, 32);
    const tag = el.tagName.toLowerCase();
    if (tag === "a") return "link";
    if (tag === "button" || tag === "summary") return "button";
    if (tag === "select") return "combobox";
    if (tag === "textarea") return "textbox";
    if (tag === "input") {
      const type = (el.getAttribute("type") || "text").toLowerCase();
      if (["submit", "button", "reset", "image"].includes(type)) return "button";
      if (type === "checkbox") return "checkbox";
      if (type === "radio") return "radio";
      if (type === "file") return "file";
      return "textbox";
    }
    if (el.isContentEditable) return "textbox";
    return "generic";
  };
  const ref = (el) => {
    let r = refOf.get(el);
    if (r === undefined) { r = next++; refOf.set(el, r); byRef.set(r, new WeakRef(el)); }
    return r;
  };
  const get = (r) => {
    const w = byRef.get(r);
    const el = w && w.deref();
    if (!el || !el.isConnected) return null;
    return el;
  };
  const describe = (el) => {
    const tag = el.tagName.toLowerCase();
    const type = tag === "input" ? (el.getAttribute("type") || "text").toLowerCase() : null;
    const form = formOf(el);
    let formAction = null;
    if (form) { try { formAction = new URL(form.getAttribute("action") || location.href, location.href).href; } catch (e) { formAction = null; } }
    return {
      tag, type, name: name(el),
      in_form: !!form,
      submits: isSubmit(el),
      password: type === "password",
      file: type === "file",
      link: tag === "a" && el.hasAttribute("href") ? el.href : null,
      form_has_password: !!form && !!form.querySelector("input[type=password i]"),
      form_action: formAction,
      form_method: form ? (form.getAttribute("method") || "get").toLowerCase() : null,
    };
  };
  globalThis.__lai = { clean, visible, ref, get, describe, name, role, isSubmit, formOf };
})();
"#;

pub const SNAPSHOT: &str = r#"
((maxElements, maxText) => {
  const L = globalThis.__lai;
  const sel = "a[href],button,input:not([type=hidden i]),select,textarea,summary,[role=button],[role=link],[role=checkbox],[role=tab],[role=menuitem],[contenteditable=''],[contenteditable=true]";
  const out = [];
  let truncated = false;
  for (const el of document.querySelectorAll(sel)) {
    if (!L.visible(el)) continue;
    if (out.length >= maxElements) { truncated = true; break; }
    const tag = el.tagName.toLowerCase();
    const type = tag === "input" ? (el.getAttribute("type") || "text").toLowerCase() : null;
    let value = null;
    if ((tag === "input" && !["password", "file", "submit", "button", "image", "reset", "checkbox", "radio"].includes(type)) || tag === "textarea") value = L.clean(el.value, 200);
    else if (tag === "select") value = L.clean(el.selectedOptions[0] ? el.selectedOptions[0].text : "", 200);
    else if (type === "checkbox" || type === "radio") value = el.checked ? "checked" : "unchecked";
    out.push({
      ref: L.ref(el), tag: tag.slice(0, 32), role: L.role(el), name: L.name(el),
      input_type: type ? type.slice(0, 32) : null, value,
      href: tag === "a" ? String(el.href).slice(0, 2048) : null,
      disabled: !!el.disabled, in_form: !!L.formOf(el), submits: L.isSubmit(el),
    });
  }
  const body = document.body ? document.body.innerText : "";
  const text = (body || "").slice(0, maxText);
  if (body && body.length > maxText) truncated = true;
  return { url: location.href, title: (document.title || "").slice(0, 500), text, elements: out, truncated };
})
"#;

pub const DESCRIBE: &str = r#"
((ref) => {
  const L = globalThis.__lai;
  if (ref === null) {
    const el = document.activeElement;
    if (!el || el === document.body) return { focused: false };
    return Object.assign({ focused: true }, L.describe(el));
  }
  const el = L.get(ref);
  if (!el) return { stale: true };
  return Object.assign({ stale: false, url: location.href }, L.describe(el));
})
"#;

pub const CLICK_POINT: &str = r#"
((ref) => {
  const el = globalThis.__lai.get(ref);
  if (!el) return { error: "stale" };
  if (el.disabled) return { error: "disabled" };
  el.scrollIntoView({ block: "center", inline: "center", behavior: "instant" });
  const r = el.getBoundingClientRect();
  if (r.width <= 0 || r.height <= 0) return { error: "hidden" };
  const x = Math.min(Math.max(r.left + r.width / 2, 0), innerWidth - 1);
  const y = Math.min(Math.max(r.top + r.height / 2, 0), innerHeight - 1);
  const hit = document.elementFromPoint(x, y);
  if (!hit || !(hit === el || el.contains(hit) || (el.labels && Array.from(el.labels).some((l) => l.contains(hit))))) return { error: "covered" };
  return { x, y };
})
"#;

pub const FOCUS_FOR_TYPING: &str = r#"
((ref) => {
  const el = globalThis.__lai.get(ref);
  if (!el) return { error: "stale" };
  if (el.disabled || el.readOnly) return { error: "disabled" };
  const tag = el.tagName.toLowerCase();
  const type = tag === "input" ? (el.getAttribute("type") || "text").toLowerCase() : null;
  const typeable = tag === "textarea" || el.isContentEditable ||
    (tag === "input" && !["checkbox", "radio", "file", "submit", "button", "image", "reset", "hidden", "range", "color"].includes(type));
  if (!typeable) return { error: "not_typeable" };
  el.scrollIntoView({ block: "center", behavior: "instant" });
  el.focus();
  if (typeof el.select === "function") el.select();
  else { const s = getSelection(); s.removeAllRanges(); const r = document.createRange(); r.selectNodeContents(el); s.addRange(r); }
  return { ok: document.activeElement === el };
})
"#;

pub const SELECT_OPTION: &str = r#"
((ref, option) => {
  const el = globalThis.__lai.get(ref);
  if (!el) return { error: "stale" };
  if (el.tagName.toLowerCase() !== "select") return { error: "not_select" };
  if (el.disabled) return { error: "disabled" };
  const want = option.trim().toLowerCase();
  const match = Array.from(el.options).find((o) => o.value.toLowerCase() === want || o.text.trim().toLowerCase() === want);
  if (!match) return { error: "no_option", options: Array.from(el.options).slice(0, 50).map((o) => o.text.trim().slice(0, 100)) };
  el.value = match.value;
  el.dispatchEvent(new Event("input", { bubbles: true }));
  el.dispatchEvent(new Event("change", { bubbles: true }));
  return { ok: true, selected: match.text.trim().slice(0, 200) };
})
"#;

pub const ELEMENT: &str = r#"
((ref) => globalThis.__lai.get(ref))
"#;

pub const READY_STATE: &str = r#"document.readyState"#;

pub const SCROLL: &str = r#"
((direction) => { const d = direction === "up" ? -1 : 1; window.scrollBy(0, d * Math.round(innerHeight * 0.8)); return { y: scrollY }; })
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn sha(text: &str) -> String {
        hex::encode(Sha256::digest(text.as_bytes()))
    }

    /// SHA-256 of each constant as the Python module defines it.
    #[test]
    fn scripts_match_the_python_module_byte_for_byte() {
        assert_eq!(
            sha(WORLD_NAME),
            "b71d4fb02201b0e5d0790e74ddfa2686635de0a82b93d55444f86f7b50a65c8b",
            "WORLD_NAME"
        );
        assert_eq!(
            sha(PRELUDE),
            "8a8ed3794ee2a8a1ef3ca70fbaa2c5451ddf6485e91bb1e6f1cfddccb9850e70",
            "PRELUDE"
        );
        assert_eq!(
            sha(SNAPSHOT),
            "5033f61a068f2aaf2908bb60749ba1895e3fb01626945c3abb092a3a9c18f5fe",
            "SNAPSHOT"
        );
        assert_eq!(
            sha(DESCRIBE),
            "bca5aac9ad5f9f6b5157fb20a8e72fbfad31a75067be7ec0f4018c15cff41a60",
            "DESCRIBE"
        );
        assert_eq!(
            sha(CLICK_POINT),
            "9c04df7a9074520e75115b8a04dbcab58eba8cc271d566d735d120044349c8ca",
            "CLICK_POINT"
        );
        assert_eq!(
            sha(FOCUS_FOR_TYPING),
            "478eeaf2663b8bc8875d188628c382db93072c6c1a26ea1dda2a3dec6acbe105",
            "FOCUS_FOR_TYPING"
        );
        assert_eq!(
            sha(SELECT_OPTION),
            "2ceb859cdd996e82cff293a458d6e087de1ab3aa7935a2ead5e5d8f7fbc95674",
            "SELECT_OPTION"
        );
        assert_eq!(
            sha(ELEMENT),
            "6b10b2c87f70e7e8f79384c8d64ddb7f355b48767be1a29febd8ad0d8a8b9acb",
            "ELEMENT"
        );
        assert_eq!(
            sha(READY_STATE),
            "57f654033b1bb7a0b300b2a172f0b0838f7431a553df9e9f8efee72b98cecd17",
            "READY_STATE"
        );
        assert_eq!(
            sha(SCROLL),
            "cf1ed9d68459782691593cc87f0ea966e45a08be4a9e7948fec8c97be3d1d780",
            "SCROLL"
        );
    }
}
