// One look at a sign-in page: fill empty fields, press the button of the filled form, and report
// what the page asks for. Runs in an isolated world: page scripts cannot see the arguments or
// change the DOM functions used here.
//
// a.origin      the only origin the user name and the password are filled into
// a.site        the only site (host or its subdomains) a verification code is filled into
// a.username, a.password, a.code   what is still to be filled in (null: nothing)
// a.submit      "username" | "password" | "code": press that form's button now
// a.choice      press the button or link with exactly this text
// a.automatic   false: only fill in; the user does the rest in the visible window
(a) => {
  const visible = (el) => {
    const r = el.getBoundingClientRect();
    const st = getComputedStyle(el);
    return r.width > 1 && r.height > 1 && st.visibility !== "hidden" && st.display !== "none"
      && Number(st.opacity) !== 0 && !el.disabled && !el.readOnly && el.getAttribute("aria-hidden") !== "true";
  };
  const attr = (el, name) => el.getAttribute(name) || "";
  const flat = (s) => (s || "").replace(/\s+/g, " ").trim();
  const inputs = Array.from(document.querySelectorAll("input")).filter(visible);
  const type = (el) => (attr(el, "type") || "text").toLowerCase();
  const auto = (el) => attr(el, "autocomplete").toLowerCase();
  const hint = (el) => [auto(el), el.name, el.id, attr(el, "aria-label"), el.placeholder].join(" ").toLowerCase();
  const pass = inputs.find((el) => type(el) === "password" && !/new-password|one-time-code/.test(auto(el)));
  const out = {
    origin: location.origin, path: location.pathname, ready: document.readyState === "complete",
    sign_in_form: false, password_form: false, filled_username: false, filled_password: false,
    filled_code: false, submitted: false, chosen: false,
    captcha: false, code: false, number: null, approve: false, message: "", choices: [],
  };
  const set = (el, value) => {
    el.focus();
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set.call(el, value);
    el.dispatchEvent(new Event("input", { bubbles: true, composed: true }));
    el.dispatchEvent(new Event("change", { bubbles: true }));
  };
  const body = document.body ? document.body.innerText || "" : "";
  const verifying = /verif|authentic|two.?factor|2.?step|passcode|security code|인증|2단계|확인 ?코드|보안 ?코드/i.test(body.slice(0, 6000));
  const texts = inputs.filter((el) => ["text", "email", "tel", "number", "password"].includes(type(el)) && el !== pass);
  const codes = texts.filter((el) => auto(el) === "one-time-code"
    || (verifying && /otp|2fa|mfa|verif|one.?time|passcode|security.?code|(^|[^a-z])(pin|code)([^a-z]|$)|인증|확인 ?코드|보안 ?코드/.test(hint(el))));
  const captchaInput = texts.some((el) => /captcha|자동입력|보안 ?문자/.test(hint(el)));
  const names = texts.filter((el) => !codes.includes(el) && ["text", "email", "tel"].includes(type(el)));
  const named = names.find((el) => /(^|\s)(username|email)(\s|$)/.test(auto(el)));
  out.password_form = !!pass;
  out.sign_in_form = !!pass || !!named;
  const user = named
    || names.find((el) => type(el) === "email" || /user|login|email|identifier|account|(^|[^a-z])id([^a-z]|$)|아이디|이메일/.test(hint(el)))
    || (pass ? names.filter((el) => el.compareDocumentPosition(pass) & Node.DOCUMENT_POSITION_FOLLOWING).pop() : undefined);
  const home = location.origin === a.origin;
  const same = location.hostname === a.site || location.hostname.endsWith("." + a.site);
  const secure = same && (location.protocol === "https:" || a.origin.startsWith("http://"));

  if (home) {
    if (user && a.username !== null && user.value === "") { set(user, a.username); out.filled_username = true; }
    if (pass && a.password !== null && pass.value === "") { set(pass, a.password); out.filled_password = true; }
  }

  out.captcha = captchaInput || Array.from(document.querySelectorAll("iframe")).some((f) => {
    const r = f.getBoundingClientRect();
    return visible(f) && r.width > 200 && r.height > 60
      && /recaptcha\/(api2|enterprise)\/(bframe|anchor.*size=normal)|hcaptcha\.com|challenges\.cloudflare\.com|arkoselabs|funcaptcha/.test(f.src);
  });
  if (!a.automatic) return out;

  // ---- what the page wants besides the user name and the password
  out.code = codes.length > 0 && secure;
  if (out.code && a.code !== null) {
    if (codes.length > 1 && codes.length >= a.code.length && codes.every((el) => el.maxLength === 1)) {
      Array.from(a.code).forEach((digit, i) => set(codes[i], digit));
    } else {
      set(codes[0], a.code);
    }
    out.filled_code = true;
  }
  const near = (s) => new RegExp("(tap|select|choose|enter|press|match|confirm)[^.]{0,80}(number|digits)|(번호|숫자)[^.]{0,30}(누르|누릅|선택|입력|탭|일치)|일치하는 (번호|숫자)", "i").test(s);
  const phone = (s) => /(check|open|use) your (phone|device|mobile)|sent (you )?(a )?(push )?(notification|request)|notification (was |has been )?sent|approve (the|this|your)? ?(sign|request|login)|github mobile|(휴대전화|휴대폰|스마트폰|기기)[^.]{0,40}(확인|알림|승인|열|탭)|알림[^.]{0,20}(보냈|전송|확인|누르)/i.test(s);
  if (!out.code && body.length < 4000 && !pass) {
    if (near(body)) {
      let best = 0;
      for (const el of document.querySelectorAll("body *")) {
        if (el.childElementCount || !/^\d{1,3}$/.test(flat(el.textContent)) || !visible(el)) continue;
        const size = parseFloat(getComputedStyle(el).fontSize);
        if (size >= 18 && size > best) { best = size; out.number = flat(el.textContent); }
      }
    }
    out.approve = phone(body);
  }

  // ---- buttons and links the user may pick from, and a few lines of what the page says
  const label = (el) => flat(el.innerText || el.value || attr(el, "aria-label"));
  const area = Array.from(document.querySelectorAll("main, [role=main]")).find(visible) || document.body || document;
  const pressable = Array.from(area.querySelectorAll("button, input[type=submit], [role=button], [role=link], a[href]"))
    .filter((el) => visible(el) && !el.closest("header, footer, nav"));
  if (a.choice !== null) {
    const picked = pressable.find((el) => label(el) === a.choice);
    if (picked) { picked.click(); out.chosen = true; }
    return out;
  }
  out.choices = [...new Set(pressable.map(label).filter((s) => s.length > 1 && s.length <= 80))].slice(0, 10);
  const alert = Array.from(document.querySelectorAll("[role=alert], [aria-live=assertive], .flash-error, .error"))
    .filter(visible).map((el) => flat(el.innerText)).find(Boolean);
  const lines = (area.innerText || "").split("\n").map(flat)
    .filter((s) => s.length > 1 && !out.choices.includes(s) && s !== out.number && s !== alert);
  out.message = [alert, ...new Set(lines.slice(0, 5))].filter(Boolean).join("\n").slice(0, 400);

  // ---- press the button of the form that was filled in
  const field = { username: home && user, password: home && pass, code: secure && codes[0] }[a.submit];
  if (field && field.value !== "" && !(a.submit === "username" && pass) && !out.captcha) {
    const usable = (root) => Array.from(root.querySelectorAll("button, input[type=submit], [role=button]")).filter(visible);
    const go = /^(sign ?in|log ?in|next|continue|verify|submit|confirm|로그인|다음|계속|확인|인증|인증하기|제출)$/i;
    const other = /passkey|패스키|apple|facebook|microsoft|with google|google로|google 계정으로|forgot|찾기|cancel|취소|back|뒤로|create|가입|another|다른|qr|show|표시|resend|재전송|다시/i;
    const pick = (root) => {
      const all = usable(root);
      return all.find((el) => go.test(label(el))) || all.find((el) => type(el) === "submit" && !other.test(label(el)));
    };
    const button = (field.form && pick(field.form)) || pick(document);
    if (button) button.click();
    else if (field.form) field.form.requestSubmit();
    out.submitted = !!button || !!field.form;
  }
  return out;
}
