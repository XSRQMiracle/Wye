import { element, t } from './view';
import type { Snapshot } from './state';

function number(value: number | null, digits = 1): string {
  return value === null || !Number.isFinite(value) ? '—' : value.toFixed(digits);
}

function group(title: string, fields: [string, string | number][]) {
  const div = element('div', 'debug-group');
  div.append(element('h3', '', title));
  const list = element('dl');
  for (const [key, value] of fields) {
    list.append(element('dt', '', t('debug.' + key)), element('dd', '', String(value)));
  }
  div.append(list);
  return div;
}

export function debug(snapshot: Snapshot) {
  const section = element('section', 'debug');
  section.append(element('h2', '', t('debug.title')));
  const c = snapshot.capture;
  if (c) {
    section.append(group(t('debug.capture'), [
      ['mode', c.mode ? t('mode.' + c.mode) : '—'], ['rate', c.rate + ' Hz'],
      ['callbacks', c.callbacks], ['peak', number(c.peak_dbfs) + ' dBFS'], ['zero_secs', number(c.zero_secs) + ' s'],
      ['quality', t('quality.' + c.quality)],
    ]));
  } else section.append(element('p', '', t('debug.no_capture')));
  for (const d of snapshot.devices) {
    const s = d.debug;
    if (!s) continue;
    section.append(group(d.name, [
      ['lambda', number(s.lambda_ms, 3) + ' / ' + number(s.target_ms, 3) + ' ms'],
      ['error', number(s.error_ms, 3) + ' ms'], ['delta', number(s.delta_ppm, 2) + ' ppm'],
      ['buffer', number(s.buffered_ms) + ' ms'], ['underruns', s.underruns], ['resyncs', s.resyncs],
      ['overflows', s.overflows], ['rates', s.rate_in + ' → ' + s.rate_out + ' Hz'],
      ['latency', number(s.reported_latency_ms) + ' / ' + number(s.calibrated_latency_ms) + ' ms'],
      ['b_min', number(s.b_min_ms) + ' (' + number(s.jitter_ms) + ') ms'], ['block', s.block_frames],
    ]));
  }
  for (const n of snapshot.notices.filter(n => n.kind === 'clock_out_of_range')) {
    section.append(element('p', 'warning', t('notice.' + n.kind, n)));
  }
  return section;
}
