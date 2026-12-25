// Adds a copy button to every block of commands, and marks the section being read.
for (const pre of document.querySelectorAll('pre')) {
  pre.tabIndex = 0; // so that a long line can be scrolled with the keyboard
  if (pre.hasAttribute('data-plain')) continue;
  const box = document.createElement('div');
  const button = document.createElement('button');
  box.className = 'box';
  button.type = 'button';
  button.textContent = 'Copy';
  pre.replaceWith(box);
  box.append(pre, button);
  button.addEventListener('click', async () => {
    try {
      await navigator.clipboard.writeText(pre.textContent);
      button.textContent = 'Copied';
    } catch {
      getSelection().selectAllChildren(pre);
      button.textContent = 'Selected';
    }
    setTimeout(() => { button.textContent = 'Copy'; }, 1600);
  });
}

const links = [...document.querySelectorAll('nav a[href^="#"]')];
const sections = links.map((a) => document.querySelector(a.hash));
function mark() {
  const atEnd = innerHeight + scrollY >= document.documentElement.scrollHeight - 2;
  let now = atEnd && scrollY > 0 ? sections.length - 1 : -1;
  if (now < 0) sections.forEach((s, i) => { if (s.getBoundingClientRect().top < innerHeight / 3) now = i; });
  links.forEach((a, i) => i === now ? a.setAttribute('aria-current', 'location') : a.removeAttribute('aria-current'));
}
addEventListener('scroll', mark, { passive: true });
addEventListener('resize', mark);
mark();
