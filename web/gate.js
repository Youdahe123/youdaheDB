// The server authorizes the installer independently of these navigation checks.
window.YDBGate = {
  require() {
    const root = document.documentElement;
    root.style.visibility = 'hidden';
    const signIn = () => location.replace('/access.html?next=console.html');
    fetch('/api/beta/session', {cache:'no-store'})
      .then(response => response.json())
      .then(session => {
        if (session.step === 'ready') root.style.visibility = '';
        else if (session.step === 'project') location.replace('/download.html');
        else signIn();
      }).catch(signIn);
  }
};
