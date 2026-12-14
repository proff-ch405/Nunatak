// The libtorrent shim. Errors are thrown as exceptions derived from
// std::exception; cxx turns them into Rust errors carrying what().

#include "nunatak-engine/cpp/engine.h"

#include <algorithm>
#include <filesystem>
#include <iterator>
#include <stdexcept>
#include <utility>
#include <vector>

#include <libtorrent/add_torrent_params.hpp>
#include <libtorrent/address.hpp>
#include <libtorrent/alert_types.hpp>
#include <libtorrent/bencode.hpp>
#include <libtorrent/create_torrent.hpp>
#include <libtorrent/error_code.hpp>
#include <libtorrent/file_storage.hpp>
#include <libtorrent/magnet_uri.hpp>
#include <libtorrent/posix_disk_io.hpp>
#include <libtorrent/read_resume_data.hpp>
#include <libtorrent/session_params.hpp>
#include <libtorrent/settings_pack.hpp>
#include <libtorrent/socket.hpp>
#include <libtorrent/torrent_info.hpp>
#include <libtorrent/torrent_status.hpp>
#include <libtorrent/version.hpp>
#include <libtorrent/write_resume_data.hpp>

#include "nunatak-engine/src/ffi.rs.h"

namespace nunatak {
namespace {

std::string hex(const char* data, std::size_t len) {
  static const char digits[] = "0123456789abcdef";
  std::string out;
  out.reserve(len * 2);
  for (std::size_t i = 0; i < len; ++i) {
    auto b = static_cast<unsigned char>(data[i]);
    out.push_back(digits[b >> 4]);
    out.push_back(digits[b & 0xf]);
  }
  return out;
}

std::string hex_v1(const lt::info_hash_t& h) { return hex(h.v1.data(), h.v1.size()); }
std::string hex_v2(const lt::info_hash_t& h) { return hex(h.v2.data(), h.v2.size()); }

// The name a torrent goes by: its v2 hash if it has one, else its v1 hash.
std::string name_for(const lt::info_hash_t& h) {
  if (h.has_v2()) return hex_v2(h);
  if (h.has_v1()) return hex_v1(h);
  throw std::runtime_error("torrent has no info hash");
}

lt::info_hash_t hashes_of(const lt::add_torrent_params& atp) {
  return atp.ti ? atp.ti->info_hashes() : atp.info_hashes;
}

// True if the two share a hash of either kind.
bool same_torrent(const lt::info_hash_t& a, const lt::info_hash_t& b) {
  return (a.has_v2() && b.has_v2() && a.v2 == b.v2) ||
         (a.has_v1() && b.has_v1() && a.v1 == b.v1);
}

lt::settings_pack make_settings(const SessionConfig& c) {
  lt::settings_pack pack;
  pack.set_str(lt::settings_pack::listen_interfaces, std::string(c.listen_interfaces));
  pack.set_str(lt::settings_pack::outgoing_interfaces, std::string(c.outgoing_interfaces));
  pack.set_str(lt::settings_pack::user_agent, std::string(c.user_agent));
  pack.set_bool(lt::settings_pack::enable_dht, c.dht);
  pack.set_bool(lt::settings_pack::enable_lsd, c.lsd);
  pack.set_bool(lt::settings_pack::enable_upnp, c.upnp);
  pack.set_bool(lt::settings_pack::enable_natpmp, c.natpmp);
  pack.set_int(lt::settings_pack::download_rate_limit, std::max(c.download_rate_limit, 0));
  pack.set_int(lt::settings_pack::upload_rate_limit, std::max(c.upload_rate_limit, 0));
  // Announce to every tracker, not only the first that answers, so an
  // account's seeding tracker beside a site's public ones is reached.
  pack.set_bool(lt::settings_pack::announce_to_all_trackers, true);
  pack.set_bool(lt::settings_pack::announce_to_all_tiers, true);
  if (c.connections_limit > 0) {
    pack.set_int(lt::settings_pack::connections_limit, c.connections_limit);
  }
  const lt::alert_category_t mask = lt::alert_category::error | lt::alert_category::status |
                                    lt::alert_category::storage |
                                    lt::alert_category::file_progress |
                                    lt::alert_category::port_mapping |
                                    lt::alert_category::performance_warning;
  pack.set_int(lt::settings_pack::alert_mask, static_cast<int>(static_cast<std::uint32_t>(mask)));
  pack.set_int(lt::settings_pack::alert_queue_size, 10000);
  return pack;
}

// Large datasets can have tens of thousands of files; libtorrent's default
// limits are lower than OpenFace's biggest parts need.
lt::load_torrent_limits torrent_limits() {
  lt::load_torrent_limits limits;
  limits.max_buffer_size = 256 * 1024 * 1024;
  limits.max_pieces = 0x800000;
  limits.max_decode_tokens = 50000000;
  return limits;
}

lt::add_torrent_params source_params(const AddParams& p) {
  const bool has_meta = !p.metainfo.empty();
  const bool has_magnet = !p.magnet.empty();
  if (has_meta == has_magnet) {
    throw std::invalid_argument("give either a .torrent file or a magnet link");
  }
  lt::add_torrent_params atp;
  if (has_meta) {
    lt::span<const char> buf(reinterpret_cast<const char*>(p.metainfo.data()),
                             static_cast<std::ptrdiff_t>(p.metainfo.size()));
    atp.ti = std::make_shared<lt::torrent_info>(buf, torrent_limits(), lt::from_span);
  } else {
    lt::error_code ec;
    atp = lt::parse_magnet_uri(std::string(p.magnet), ec);
    if (ec) throw std::invalid_argument("not a usable magnet link: " + ec.message());
  }
  return atp;
}

Status to_status(const lt::torrent_status& st, const std::string& name) {
  Status s;
  s.torrent = rust::String(name);
  s.name = rust::String(st.name);
  s.state = static_cast<std::uint8_t>(st.state);
  s.paused = static_cast<bool>(st.flags & lt::torrent_flags::paused);
  s.has_metadata = st.has_metadata;
  s.progress_ppm = static_cast<std::uint32_t>(std::max(st.progress_ppm, 0));
  s.total_wanted = st.total_wanted;
  s.total_wanted_done = st.total_wanted_done;
  s.download_rate = st.download_payload_rate;
  s.upload_rate = st.upload_payload_rate;
  s.all_time_upload = st.all_time_upload;
  s.all_time_download = st.all_time_download;
  s.peers = st.num_peers;
  s.seeds = st.num_seeds;
  s.swarm_seeds = st.num_complete;
  s.swarm_peers = st.num_incomplete;
  s.error = rust::String(st.errc ? st.errc.message() : std::string());
  s.save_path = rust::String(st.save_path);
  return s;
}

Alert make_alert(AlertKind kind, const std::string& torrent, std::string message = {}) {
  Alert a;
  a.kind = kind;
  a.torrent = rust::String(torrent);
  a.index = -1;
  a.port = -1;
  a.message = rust::String(message);
  return a;
}

}  // namespace

Engine::Engine(const SessionConfig& config) {
  lt::session_params params;
  params.settings = make_settings(config);
  if (config.posix_disk_io) params.disk_io_constructor = lt::posix_disk_io_constructor;
  session_ = std::make_unique<lt::session>(std::move(params));
  if (config.paused) session_->pause();
}

Engine::~Engine() = default;

void Engine::apply_config(const SessionConfig& config) {
  session_->apply_settings(make_settings(config));
  if (config.paused) {
    session_->pause();
  } else {
    session_->resume();
  }
}

const lt::torrent_handle& Engine::find(rust::Str torrent) const {
  auto it = torrents_.find(std::string(torrent));
  if (it == torrents_.end()) throw std::out_of_range("no such torrent: " + std::string(torrent));
  return it->second;
}

std::string Engine::name_of(const lt::info_hash_t& hashes) const {
  if (hashes.has_v2()) {
    auto it = names_.find(hex_v2(hashes));
    if (it != names_.end()) return it->second;
  }
  if (hashes.has_v1()) {
    auto it = names_.find(hex_v1(hashes));
    if (it != names_.end()) return it->second;
  }
  return {};
}

void Engine::remember(const lt::info_hash_t& hashes, const std::string& name) {
  if (hashes.has_v1()) names_[hex_v1(hashes)] = name;
  if (hashes.has_v2()) names_[hex_v2(hashes)] = name;
}

void Engine::forget(const lt::info_hash_t& hashes) {
  if (hashes.has_v1()) names_.erase(hex_v1(hashes));
  if (hashes.has_v2()) names_.erase(hex_v2(hashes));
}

rust::String Engine::add_torrent(const AddParams& params) {
  lt::add_torrent_params atp = source_params(params);
  const lt::info_hash_t requested = hashes_of(atp);
  const std::string name = name_for(requested);

  const std::string existing = name_of(requested);
  if (!existing.empty() && torrents_.count(existing) != 0) return rust::String(existing);

  if (!params.resume.empty()) {
    lt::error_code ec;
    lt::span<const char> buf(reinterpret_cast<const char*>(params.resume.data()),
                             static_cast<std::ptrdiff_t>(params.resume.size()));
    lt::add_torrent_params resumed = lt::read_resume_data(buf, ec);
    if (ec) {
      notices_.push_back("ignoring resume data for " + name + ": " + ec.message());
    } else if (!same_torrent(hashes_of(resumed), requested)) {
      notices_.push_back("ignoring resume data for " + name + ": it is for another torrent");
    } else {
      if (!resumed.ti) resumed.ti = atp.ti;
      atp = std::move(resumed);
    }
  }

  // The daemon decides where files live and what to fetch, not old resume
  // data. Torrents are never queued: the daemon decides what runs.
  atp.save_path = std::string(params.save_path);
  if (!params.file_priorities.empty()) {
    atp.file_priorities.clear();
    for (std::uint8_t p : params.file_priorities) {
      atp.file_priorities.push_back(lt::download_priority_t(p));
    }
  }
  atp.flags &= ~(lt::torrent_flags::auto_managed | lt::torrent_flags::paused |
                 lt::torrent_flags::seed_mode);
  atp.flags |= lt::torrent_flags::update_subscribe;
  if (params.paused) atp.flags |= lt::torrent_flags::paused;
  if (params.seed_mode) atp.flags |= lt::torrent_flags::seed_mode;

  const lt::info_hash_t known = hashes_of(atp);
  lt::torrent_handle h = session_->add_torrent(std::move(atp));
  torrents_[name] = h;
  remember(requested, name);
  remember(known, name);
  if (params.stop_at_metadata && !h.torrent_file()) stop_at_metadata_.insert(name);
  return rust::String(name);
}

void Engine::remove_torrent(rust::Str torrent, bool delete_files) {
  auto it = torrents_.find(std::string(torrent));
  if (it == torrents_.end()) throw std::out_of_range("no such torrent: " + std::string(torrent));
  const lt::remove_flags_t flags = delete_files ? lt::session::delete_files : lt::remove_flags_t{};
  session_->remove_torrent(it->second, flags);
  torrents_.erase(it);
}

void Engine::pause_torrent(rust::Str torrent) { find(torrent).pause(); }

void Engine::resume_torrent(rust::Str torrent) { find(torrent).resume(); }

void Engine::recheck_torrent(rust::Str torrent) { find(torrent).force_recheck(); }

void Engine::set_file_priorities(rust::Str torrent, rust::Slice<const std::uint8_t> priorities) {
  std::vector<lt::download_priority_t> prio;
  prio.reserve(priorities.size());
  for (std::uint8_t p : priorities) prio.push_back(lt::download_priority_t(p));
  find(torrent).prioritize_files(prio);
}

void Engine::set_save_path(rust::Str torrent, rust::Str save_path) {
  // reset_save_path only records the new folder; the files are already there.
  find(torrent).move_storage(std::string(save_path), lt::move_flags_t::reset_save_path);
}

void Engine::rename_file(rust::Str torrent, std::uint32_t index, rust::Str path) {
  const lt::torrent_handle& h = find(torrent);
  std::shared_ptr<const lt::torrent_info> ti = h.torrent_file();
  if (!ti) throw std::runtime_error("the torrent's metadata has not arrived yet");
  if (static_cast<int>(index) >= ti->files().num_files()) {
    throw std::out_of_range("no such file index");
  }
  h.rename_file(lt::file_index_t(static_cast<int>(index)), std::string(path));
}

void Engine::add_tracker(rust::Str torrent, rust::Str url) {
  const lt::torrent_handle& h = find(torrent);
  const std::string u(url);
  for (const lt::announce_entry& e : h.trackers()) {
    if (e.url == u) return;
  }
  lt::announce_entry entry(u);
  // A tier of its own, so it is announced to alongside the others.
  entry.tier = 0;
  h.add_tracker(entry);
}

void Engine::connect_peer(rust::Str torrent, rust::Str ip, std::uint16_t port) {
  const lt::address addr = lt::make_address(std::string(ip));
  find(torrent).connect_peer(lt::tcp::endpoint(addr, port));
}

rust::Vec<File> Engine::files(rust::Str torrent) const {
  std::shared_ptr<const lt::torrent_info> ti = find(torrent).torrent_file();
  if (!ti) throw std::runtime_error("the torrent's metadata has not arrived yet");
  const lt::file_storage& fs = ti->files();
  std::vector<std::int64_t> progress;
  find(torrent).file_progress(progress, lt::torrent_handle::piece_granularity);
  rust::Vec<File> out;
  out.reserve(static_cast<std::size_t>(fs.num_files()));
  for (lt::file_index_t i : fs.file_range()) {
    File f;
    f.index = static_cast<std::uint32_t>(static_cast<int>(i));
    f.path = rust::String(fs.file_path(i));
    f.size = fs.file_size(i);
    f.pad = fs.pad_file_at(i);
    const auto at = static_cast<std::size_t>(static_cast<int>(i));
    f.done = at < progress.size() ? progress[at] : 0;
    out.push_back(std::move(f));
  }
  return out;
}

rust::Vec<Status> Engine::statuses() const {
  rust::Vec<Status> out;
  for (const auto& [name, h] : torrents_) {
    if (h.is_valid()) out.push_back(to_status(h.status(), name));
  }
  return out;
}

std::size_t Engine::save_resume_all() {
  std::size_t asked = 0;
  for (const auto& entry : torrents_) {
    const lt::torrent_handle& h = entry.second;
    if (!h.is_valid()) continue;
    h.save_resume_data(lt::torrent_handle::save_info_dict | lt::torrent_handle::only_if_modified);
    ++asked;
  }
  return asked;
}

void Engine::post_updates() { session_->post_torrent_updates(); }

void Engine::pause_session() { session_->pause(); }

bool Engine::wait_for_alert(std::int32_t ms) {
  return session_->wait_for_alert(lt::milliseconds(ms)) != nullptr;
}

void Engine::pop_alerts(rust::Vec<Alert>& alerts, rust::Vec<Status>& statuses) {
  for (std::string& n : notices_) alerts.push_back(make_alert(AlertKind::Notice, {}, n));
  notices_.clear();

  std::vector<lt::alert*> batch;
  session_->pop_alerts(&batch);
  for (lt::alert* a : batch) {
    if (auto* s = lt::alert_cast<lt::state_update_alert>(a)) {
      for (const lt::torrent_status& st : s->status) {
        std::string name = name_of(st.info_hashes);
        if (!name.empty()) statuses.push_back(to_status(st, name));
      }
    } else if (auto* l = lt::alert_cast<lt::listen_succeeded_alert>(a)) {
      if (l->socket_type != lt::socket_type_t::tcp) continue;
      Alert out = make_alert(AlertKind::Listening, {}, l->address.to_string());
      out.port = l->port;
      alerts.push_back(std::move(out));
    } else if (auto* l = lt::alert_cast<lt::listen_failed_alert>(a)) {
      alerts.push_back(make_alert(AlertKind::ListenFailed, {}, l->message()));
    } else if (auto* m = lt::alert_cast<lt::metadata_received_alert>(a)) {
      // A magnet link only carried one hash; learn the other.
      const lt::info_hash_t hashes = m->handle.info_hashes();
      const std::string name = name_of(hashes);
      if (!name.empty()) remember(hashes, name);
      // Pausing here, while alerts are handled, beats the daemon's next
      // look by seconds: no piece has been requested yet.
      if (stop_at_metadata_.erase(name) != 0) m->handle.pause();
      alerts.push_back(make_alert(AlertKind::MetadataReceived, name));
    } else if (auto* c = lt::alert_cast<lt::torrent_checked_alert>(a)) {
      alerts.push_back(make_alert(AlertKind::Checked, name_of(c->handle.info_hashes())));
    } else if (auto* f = lt::alert_cast<lt::file_completed_alert>(a)) {
      Alert out = make_alert(AlertKind::FileCompleted, name_of(f->handle.info_hashes()));
      out.index = static_cast<int>(f->index);
      alerts.push_back(std::move(out));
    } else if (auto* r = lt::alert_cast<lt::file_renamed_alert>(a)) {
      Alert out = make_alert(AlertKind::FileRenamed, name_of(r->handle.info_hashes()),
                             r->new_name());
      out.index = static_cast<int>(r->index);
      alerts.push_back(std::move(out));
    } else if (auto* r = lt::alert_cast<lt::file_rename_failed_alert>(a)) {
      Alert out = make_alert(AlertKind::FileRenameFailed, name_of(r->handle.info_hashes()),
                             r->error.message());
      out.index = static_cast<int>(r->index);
      alerts.push_back(std::move(out));
    } else if (auto* f = lt::alert_cast<lt::torrent_finished_alert>(a)) {
      alerts.push_back(make_alert(AlertKind::Finished, name_of(f->handle.info_hashes())));
    } else if (auto* r = lt::alert_cast<lt::torrent_removed_alert>(a)) {
      const std::string name = name_of(r->info_hashes);
      forget(r->info_hashes);
      alerts.push_back(make_alert(AlertKind::Removed, name));
    } else if (auto* e = lt::alert_cast<lt::torrent_error_alert>(a)) {
      alerts.push_back(
          make_alert(AlertKind::TorrentError, name_of(e->handle.info_hashes()), e->message()));
    } else if (auto* e = lt::alert_cast<lt::file_error_alert>(a)) {
      alerts.push_back(
          make_alert(AlertKind::TorrentError, name_of(e->handle.info_hashes()), e->message()));
    } else if (auto* e = lt::alert_cast<lt::storage_moved_failed_alert>(a)) {
      alerts.push_back(
          make_alert(AlertKind::TorrentError, name_of(e->handle.info_hashes()), e->message()));
    } else if (auto* r = lt::alert_cast<lt::save_resume_data_alert>(a)) {
      Alert out = make_alert(AlertKind::ResumeData, name_of(r->params.info_hashes));
      std::vector<char> buf = lt::write_resume_data_buf(r->params);
      out.data.reserve(buf.size());
      for (char c : buf) out.data.push_back(static_cast<std::uint8_t>(c));
      alerts.push_back(std::move(out));
    } else if (auto* r = lt::alert_cast<lt::save_resume_data_failed_alert>(a)) {
      const bool unchanged = r->error.category() == lt::libtorrent_category() &&
                             r->error.value() == lt::errors::resume_data_not_modified;
      alerts.push_back(make_alert(unchanged ? AlertKind::ResumeSkipped : AlertKind::ResumeFailed,
                                  name_of(r->handle.info_hashes()), r->message()));
    } else if (lt::alert_cast<lt::portmap_alert>(a) || lt::alert_cast<lt::portmap_error_alert>(a) ||
               lt::alert_cast<lt::performance_alert>(a) ||
               lt::alert_cast<lt::session_error_alert>(a)) {
      alerts.push_back(make_alert(AlertKind::Notice, {}, a->message()));
    }
  }
}

std::unique_ptr<Engine> new_engine(const SessionConfig& config) {
  return std::make_unique<Engine>(config);
}

rust::String source_id(const AddParams& params) {
  return rust::String(name_for(hashes_of(source_params(params))));
}

rust::Vec<std::uint8_t> create_torrent(rust::Str path, std::int32_t piece_size,
                                       rust::Slice<const rust::String> web_seeds) {
  std::filesystem::path root{std::string(path)};
  if (!root.has_filename()) root = root.parent_path();  // drop a trailing slash
  lt::file_storage fs;
  lt::add_files(fs, root.string());
  if (fs.num_files() == 0) throw std::runtime_error("no files under " + root.string());
  lt::create_torrent ct(fs, piece_size);
  for (const rust::String& ws : web_seeds) ct.add_url_seed(std::string(ws));
  lt::set_piece_hashes(ct, root.parent_path().string());
  std::vector<char> buf;
  lt::bencode(std::back_inserter(buf), ct.generate());
  rust::Vec<std::uint8_t> out;
  out.reserve(buf.size());
  for (char c : buf) out.push_back(static_cast<std::uint8_t>(c));
  return out;
}

rust::String libtorrent_version() { return rust::String(lt::version()); }

}  // namespace nunatak
