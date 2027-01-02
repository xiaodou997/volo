// Render the device's local clock and the offset at this instant, not today's
// offset: a clock rollback can produce two different runs at the same hour.
export function formatRunTime(value: string, style: 'compact' | 'journal' = 'compact'): string {
  const journal = style === 'journal';
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return journal ? '时间未知' : value;

  const local = date.toLocaleString(journal ? 'zh-CN' : undefined, {
    year: journal ? 'numeric' : undefined, month: '2-digit', day: '2-digit',
    hour: '2-digit', minute: '2-digit', second: '2-digit', hourCycle: 'h23',
  });
  const offset = -date.getTimezoneOffset();
  // A minus sign, unlike a hyphen, keeps the offset together on narrow cards.
  const sign = offset < 0 ? '−' : '+';
  const minutes = Math.abs(offset);
  const hours = String(Math.floor(minutes / 60)).padStart(2, '0');
  const remainder = String(minutes % 60).padStart(2, '0');
  return `${local} UTC${sign}${hours}:${remainder}`;
}
