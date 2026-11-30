export type Mode = 'reference' | 'takeover';
export type Policy = 'auto' | 'prefer_reference' | 'prefer_takeover';
export type Status =
  | {kind: 'idle' | 'paused' | 'starting' | 'needs_permission'}
  | {kind: 'running'; mode: Mode}
  | {kind: 'recovering'; attempt: number}
  | {kind: 'failed'; reason: string};

export interface DeviceDebug {
  lambda_ms: number; target_ms: number; error_ms: number; delta_ppm: number;
  buffered_ms: number; underruns: number; resyncs: number; overflows: number;
  saturated: number; rate_in: number; rate_out: number; block_frames: number;
  reported_latency_ms: number; calibrated_latency_ms: number | null;
  b_min_ms: number; jitter_ms: number;
}

export interface CaptureDebug {
  mode: Mode | null; rate: number; callbacks: number; peak_dbfs: number | null;
  zero_secs: number; quality: string;
}

export interface Device {
  id: string; name: string; transport: string; is_default: boolean; enabled: boolean;
  volume: number | null; offset_ms: number; calibrated: boolean; needs_calibration: boolean;
  reported_latency_ms: number; calibrated_latency_ms: number | null;
  high_latency: boolean; state: {kind: string; message?: string}; late_by_ms: number;
  debug: DeviceDebug | null;
}

export interface Notice {
  kind: string; [field: string]: string | number | null;
}

export interface Preferences {
  language: string; launch_at_login: boolean; show_advanced: boolean;
  high_quality: boolean; show_virtual: boolean; follow_system_volume: boolean;
  show_debug: boolean; alignment_clicks: boolean;
}

export interface Snapshot {
  status: Status; devices: Device[]; notices: Notice[]; policy: Policy;
  settings: Preferences; capture: CaptureDebug | null; calibrating: boolean;
}
