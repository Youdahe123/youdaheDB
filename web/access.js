// The access-code box. An invite code signs in and goes to the (public)
// download page. Anything not shaped like a code is tried as the admin
// secret; a wrong one gets the same answer as a wrong code.
const el = (id) => document.getElementById(id);
const codeForm = el('code-form'), codeInput = el('access-code'), codeErr = el('code-err');
async function api(route, body) {
  const response = await fetch('/api/beta/' + route, {
    method: 'POST', headers: {'Content-Type': 'application/json'}, body: JSON.stringify(body),
  });
  const result = await response.json().catch(() => ({}));
  if (!response.ok || !result.step) throw new Error(result.error || 'Something went wrong. Please try again.');
  return result;
}
codeForm.onsubmit = async (e) => {
  e.preventDefault();
  const submit = codeForm.querySelector('button');
  if (submit.disabled) return;
  submit.disabled = true;
  codeErr.className = 'gerr gok';
  codeErr.textContent = 'Checking access code…';
  try {
    const value = codeInput.value.trim();
    if (!/^(YDB)?[0-9A-Z]{16}$/i.test(value.replace(/[\s-]+/g, ''))) {
      const r = await fetch('/api/admin/login', {
        method: 'POST', headers: {'Content-Type': 'application/json'}, body: JSON.stringify({token: value}),
      });
      if (r.ok) return location.replace('/admin.html');
      throw new Error(r.status === 429 ? 'Too many attempts. Wait 10 minutes and try again.' : 'That access code isn\'t valid.');
    }
    await api('code', {code: value});
    location.replace('/download.html');
  } catch (e) {
    codeErr.className = 'gerr';
    codeErr.textContent = e.message;
    codeInput.select();
  } finally {
    submit.disabled = false;
  }
};
// An old invite link (?code=…) fills the box and submits once, then leaves the URL.
const params = new URLSearchParams(location.search);
if (params.has('code')) {
  codeInput.value = params.get('code');
  params.delete('code');
  history.replaceState(null, '', location.pathname + (params.size ? '?' + params : '') + location.hash);
  codeForm.requestSubmit();
}
