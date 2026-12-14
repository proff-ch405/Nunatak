// Shapes of the daemon's JSON answers, as far as the UI uses them.

export interface AuthStatus {
  setup_required: boolean;
  authenticated: boolean;
  csrf_token: string | null;
}

export interface Volume {
  name: string;
  path: string;
  roles: ("download" | "archive")[];
  budget_bytes: number;
  used_bytes: number;
  reserved_bytes: number;
  available_bytes: number;
  probe: { ok: boolean; error: string | null; total_bytes: number | null; available_bytes: number | null } | null;
}

export interface Storage {
  configured: boolean;
  volumes: Volume[];
}

export interface EngineStatus {
  state: string;
  version: string | null;
  libtorrent: string | null;
  listening: string[];
  restarts: number;
  last_error: string | null;
}

export interface VpnStatus {
  configured: boolean;
  vpn: string | null;
  forwarded_port: number | null;
  engine_port: number | null;
  checked_at: string | null;
  error: string | null;
}

export interface Provider {
  name: string;
  kind: string;
  enabled: boolean;
  last_sync_at: string | null;
  last_error: string | null;
  listings: number;
  stale_listings: number;
}

export interface CatalogRow {
  provider: string;
  external_id: string;
  repo_type: string;
  repo_id: string;
  revision: string | null;
  subset: string | null;
  license: string | null;
  tier: number | null;
  health: string | null;
  seeders: number | null;
  size_bytes: number | null;
  file_count: number | null;
  ready: boolean;
  security_status: string | null;
  /** Already downloaded or seeding here. */
  held: boolean;
}

export interface CatalogPage {
  total: number;
  limit: number;
  offset: number;
  items: CatalogRow[];
}

export interface TorrentStatus {
  state: string;
  progress_ppm: number;
  download_rate: number;
  upload_rate: number;
  peers: number;
}

export interface Held {
  torrent_id: number;
  repo_id: string | null;
  provider: string | null;
  external_id: string | null;
  volume: string;
  state: string | null;
  engine: TorrentStatus | null;
}

export interface Job {
  id: number;
  kind: string;
  state: string;
  torrent_id: number | null;
  target: { provider?: string; external_id?: string } & Record<string, unknown>;
  progress: Record<string, unknown> | null;
  attempts: number;
  error: string | null;
  created_at: string;
  updated_at: string;
}

export interface Breakdown {
  total: number;
}

export interface PlanAction {
  kind: "fetch" | "remove";
  repo_id: string | null;
  external_id: string | null;
  size: number | null;
  volume: string | null;
  score: Breakdown;
  reason: string | null;
  done: boolean;
  error: string | null;
}

export interface Scored {
  provider: string;
  external_id: string;
  repo_id: string;
  subset: string | null;
  size: number | null;
  score: Breakdown;
  decision: string;
  volume: string | null;
}

export interface Plan {
  generated_at: string;
  mode: "off" | "dry_run" | "on";
  strategy: string;
  counts: Record<string, number>;
  actions: PlanAction[];
  top: Scored[];
}

export interface ServedFile {
  path: string;
  size: number;
  sha256: string | null;
}

export interface TokenInfo {
  id: number;
  torrent_id: number;
  prefix: string;
  label: string | null;
  created_at: string;
  expires_at: string;
  revoked_at: string | null;
  active: boolean;
}

export interface CreatedToken {
  id: number;
  token: string;
  manifest: string;
  files: number;
  bytes: number;
  expires_at: string;
}
