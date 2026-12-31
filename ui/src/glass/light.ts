/**
 * White words and icons have to stay readable on any picture. Nothing changes
 * up to `knee`; above it brightness levels off towards `knee + room`. All three
 * channels are scaled alike, so a bright colour gets deeper and does not turn
 * grey or change hue. `icons` touches only bright scenes, `text` starts
 * earlier.
 */
export const LIMITS = { icons: { knee: 0.36, room: 0.17 }, text: { knee: 0.2, room: 0.26 } };

const LUMA = '.2126 .7152 .0722 0 0  .2126 .7152 .0722 0 0  .2126 .7152 .0722 0 0  0 0 0 1 0';

function filter(name: string, { knee, room }: { knee: number; room: number }) {
  const share = Array.from({ length: 33 }, (_, i) => {
    const x = i / 32;
    return (x <= knee ? 1 : (knee + room * (1 - Math.exp((knee - x) / room))) / x).toFixed(3);
  }).join(' ');
  const table = ['R', 'G', 'B'].map((c) => `<feFunc${c} type="table" tableValues="${share}"/>`).join('');
  return `<filter id="glass-${name}" x="0" y="0" width="1" height="1" color-interpolation-filters="sRGB">
    <feColorMatrix type="matrix" values="${LUMA}"/><feComponentTransfer result="share">${table}</feComponentTransfer>
    <feBlend in="SourceGraphic" in2="share" mode="multiply"/></filter>`;
}

/** Puts the filters `#glass-icons` and `#glass-text` in the page, once. */
export function placeFilters() {
  if (document.getElementById('glass-light')) return;
  const host = document.createElement('div');
  host.id = 'glass-light';
  host.className = 'glass-defs';
  host.setAttribute('aria-hidden', 'true');
  host.innerHTML = `<svg>${filter('icons', LIMITS.icons)}${filter('text', LIMITS.text)}</svg>`;
  document.body.append(host);
}
