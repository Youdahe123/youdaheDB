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
