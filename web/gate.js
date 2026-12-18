// The server authorizes the installer independently of these navigation checks.
window.YDBGate = {
  require() {
    const root = document.documentElement;
    root.style.visibility = 'hidden';
    // a hidden page has nothing to animate from: skip the page transition
    // so the redirect doesn't abort it with an uncaught error
    addEventListener('pageswap', e => {
      if (root.style.visibility === 'hidden') e.viewTransition?.skipTransition();
    });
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
