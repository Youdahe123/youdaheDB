// All beta entry points use the existing sandbox form and the server session.
const el = id => document.getElementById(id);
const form = el('gform'), code = el('gcode'), error = el('gerr');
const send = el('send-code'), status = el('send-status');
async function api(route, body) {
  const response = await fetch('/api/beta/' + route, body ? {
    method:'POST', headers:{'Content-Type':'application/json'}, body:JSON.stringify(body)
  } : {cache:'no-store'});
  const result = await response.json().catch(()=>({}));
  if (!response.ok || !result.step) throw new Error(result.error || 'Sandbox unavailable. Please try again.');
  return result;
}
function onward(state) {
  if (state.step === 'ready' || state.step === 'project') location.replace('/download.html');
}
async function init() {
  const session = await api('session');
  el('request-code').hidden = session.preview === true;
  onward(session);
  return session;
}
const session = init().catch(e=>{error.textContent=e.message;});
form.onsubmit = async e => {
  e.preventDefault();
  const submit = form.querySelector('button');
  submit.disabled = true;
  error.textContent = 'Checking passcode…';
  try {
    const current = await session;
    if (current?.preview) await api('start',{email:current.testEmail});
    else if ((await api('session')).step !== 'verify') {
      throw new Error('Request a code below, then enter it in this browser.');
    }
    onward(await api('verify',{code:code.value.trim()}));
  } catch (e) {
    error.textContent = e.message;
    code.select();
  } finally {submit.disabled = false;}
};
send.onsubmit = async e => {
  e.preventDefault();
  const submit = send.querySelector('button');
  submit.disabled = true;
  status.textContent = 'Requesting a code…';
  try {
    await api('start',{email:el('invite-email').value});
    status.className = 'gerr gok';
    status.textContent = 'If invited, you’ll receive a code by email. It expires in 10 minutes.';
    error.textContent = '';
    code.focus();
  } catch (e) {
    status.className = 'gerr';
    status.textContent = e.message;
  } finally {submit.disabled=false;}
};

// Permanent access codes: one input, no email round trip. A ?code= link
// (from the invite email) fills it in and submits once, then leaves the URL.
const codeForm = el('code-form'), codeInput = el('access-code'), codeErr = el('code-err');
const toggle = el('use-code');
function showCode(open) {
  codeForm.hidden = !open;
  toggle.setAttribute('aria-expanded', String(open));
  toggle.textContent = open ? 'Use a passcode instead' : 'I have an access code';
  form.hidden = open;
}
toggle.onclick = () => {
  showCode(codeForm.hidden);
  (codeForm.hidden ? code : codeInput).focus();
};
codeForm.onsubmit = async e => {
  e.preventDefault();
  const submit = codeForm.querySelector('button');
  if (submit.disabled) return;
  submit.disabled = true;
  codeErr.className = 'gerr gok';
  codeErr.textContent = 'Checking access code…';
  try {
    const value = codeInput.value.trim();
    // Anything that isn't shaped like a YDB code is tried as the admin secret.
    // A wrong one gets the same answer as a wrong code.
    if (!/^(YDB)?[0-9A-Z]{16}$/i.test(value.replace(/[\s-]+/g, ''))) {
      const r = await fetch('/api/admin/login', {
        method:'POST', headers:{'Content-Type':'application/json'}, body:JSON.stringify({token:value})
      });
      if (r.ok) return location.replace('/admin.html');
      throw new Error(r.status === 429 ? 'Too many attempts. Wait 10 minutes and try again.' : 'That access code isn\'t valid.');
    }
    onward(await api('code',{code:value}));
  } catch (e) {
    codeErr.className = 'gerr';
    codeErr.textContent = e.message;
    codeInput.select();
  } finally {submit.disabled = false;}
};
const params = new URLSearchParams(location.search);
if (params.has('code')) {
  codeInput.value = params.get('code');
  params.delete('code');
  history.replaceState(null, '', location.pathname + (params.size ? '?' + params : '') + location.hash);
  showCode(true);
  session.then(() => codeForm.requestSubmit());
}
