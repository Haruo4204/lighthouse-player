type Room = { grow: number; shift: number };
const rows = new WeakMap<HTMLElement, Map<Element, Room>>();

/**
 * Lets one item of a row take more space. Everything after it moves right by
 * `grow`; the whole row moves left by `shift` when there is no space on the
 * right. The items are moved, never resized or reflowed, and the scroll
 * position stays where it is. Two items can be on the move at once: one
 * closing while the next one opens.
 */
export function makeRoom(row: HTMLElement, item: Element, grow: number, shift: number) {
  let open = rows.get(row);
  if (!open) rows.set(row, open = new Map());
  if (Math.abs(grow) < .3 && Math.abs(shift) < .3) open.delete(item);
  else open.set(item, { grow, shift });
  let offset = 0;
  for (const room of open.values()) offset -= room.shift;
  for (const child of row.children) {
    if (child instanceof HTMLElement) child.style.translate = offset ? `${offset.toFixed(2)}px` : "";
    offset += open.get(child)?.grow ?? 0;
  }
}
