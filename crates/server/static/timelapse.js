(() => {
  const list = [...document.querySelectorAll('#lapse-frames li')].map((li) => li.dataset);
  if (!list.length) return;
  const pic = document.getElementById('lapse-pic');
  const at = document.getElementById('lapse-at');
  const when = document.getElementById('lapse-when');
  const play = document.getElementById('lapse-play');
  const fmt = new Intl.DateTimeFormat(undefined, { dateStyle: 'medium', timeStyle: 'short' });
  const url = (n) => '?pic=' + list[n].pic;
  let i = 0;
  let timer = null;
  let settle = null;

  const label = (n) => {
    i = n;
    at.value = n;
    when.textContent = `${fmt.format(new Date(list[n].ts * 1000))} · ${list[n].app}`;
  };
  const show = (n) => {
    label(n);
    pic.src = url(n);
    pic.alt = `Frame ${n + 1} of ${list.length}`;
  };
  const stop = () => {
    clearInterval(timer);
    timer = null;
    play.textContent = 'Play';
  };

  // Each picture is a request, so dragging the slider only loads the one it stops on, and only playing loads ahead.
  play.addEventListener('click', () => {
    if (timer) return stop();
    if (i >= list.length - 1) show(0);
    play.textContent = 'Pause';
    timer = setInterval(() => {
      if (!pic.complete) return;
      if (i >= list.length - 1) return stop();
      show(i + 1);
      if (i + 1 < list.length) new Image().src = url(i + 1);
    }, 250);
  });
  at.addEventListener('input', () => {
    stop();
    label(+at.value);
    clearTimeout(settle);
    settle = setTimeout(() => show(i), 150);
  });
  show(0);
})();
