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
  /** Download volumes held back while the archive catches up. */
  pressure?: { volumes: string[]; download_limit: number | null };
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
  held: boolean;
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
  snapshot_id: number | null;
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
  /** Why the admin wants it kept: "pin", "follow", "manual". */
  intents: string[];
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
  /** Set when the files fit in one ZIP. */
  zip: string | null;
  files: number;
  bytes: number;
  expires_at: string;
}

export interface Follow {
  repo_type: string;
  repo_id: string;
  auto_fetch: boolean;
  /** File patterns automatic downloads fetch; empty for every file. */
  file_filter?: string[];
  created_at?: string | null;
}

export interface SnapshotHeld {
  torrent_id: number;
  provider: string | null;
  subset: string | null;
  volume: string;
  engine_state: string | null;
}

export interface Snapshot {
  id: number;
  repo_type: string;
  repo_id: string;
  revision: string | null;
  license: string | null;
  first_seen_at: string;
  file_count: number;
  total_size: number;
  files_held: number;
  pinned: boolean;
  manual: boolean;
  follow: Follow | null;
  listings: CatalogRow[];
  held: SnapshotHeld[];
  other_revisions: { id: number; revision: string | null; first_seen_at: string; held: boolean }[];
}

export interface TreeEntry {
  name: string;
  path: string;
  dir: boolean;
  size: number;
  files: number;
  files_held: number;
  sha256: string | null;
}

export interface TreePage {
  path: string;
  total: number;
  offset: number;
  entries: TreeEntry[];
}

export interface Found {
  lookup: { kind: "repository" | "torrent" | "hash" } & Record<string, unknown>;
  items: CatalogRow[];
  note: string | null;
}

export interface AuditEntry {
  id: number;
  at: string;
  actor: string;
  action: string;
  target: string | null;
  detail: unknown;
}

export interface Weights {
  tier?: number | null;
  scarcity?: number | null;
  intent?: number | null;
  usage?: number | null;
  size?: number | null;
}

export interface PlannerSettings {
  mode: "off" | "dry_run" | "on";
  strategy: "endangered-first" | "user-first" | "balanced";
  weights: Weights;
  interval_minutes: number;
  max_active_downloads: number;
  fill_percent: number;
  hysteresis_percent: number;
  min_score: number;
  allowed_security: string[];
  protected_max_tier: number | null;
  swap_margin: number | null;
}

export interface PlannerSettingsView {
  settings: PlannerSettings;
  file: PlannerSettings;
  saved: boolean;
}

/** Rates and the active seeding set, from `/settings/transfers`. Bytes per second; 0 for none. */
export interface Transfers {
  download_rate_limit: number;
  upload_rate_limit: number;
  max_active_seeds: number;
  client_max_rate: number;
}

export interface TransfersView {
  settings: Transfers;
  file: Transfers;
  saved: boolean;
}

export interface StatsMove {
  job_id: number;
  state: string;
  label: string;
  progress: Record<string, unknown> | null;
}

/** What Nunatak gave back and what is moving, from `/stats`. */
export interface Stats {
  uploaded_bytes: number;
  downloaded_bytes: number;
  ratio: number | null;
  served_count: number;
  served_bytes: number;
  top: { torrent_id: number; label: string; uploaded_bytes: number; downloaded_bytes: number }[];
  moves: StatsMove[];
  rolling: StatsMove[];
}
