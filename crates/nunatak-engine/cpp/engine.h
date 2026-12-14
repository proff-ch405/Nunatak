// A thin wrapper around a libtorrent session, called from Rust through cxx.
// See src/ffi.rs for the interface and what each call means.
#pragma once

#include <cstddef>
#include <cstdint>
#include <map>
#include <memory>
#include <set>
#include <string>
#include <vector>

#include <libtorrent/session.hpp>
#include <libtorrent/torrent_handle.hpp>

#include "rust/cxx.h"

namespace nunatak {

struct SessionConfig;
struct AddParams;
struct Alert;
struct Status;
struct File;

class Engine {
 public:
  explicit Engine(const SessionConfig& config);
  ~Engine();
  Engine(const Engine&) = delete;
  Engine& operator=(const Engine&) = delete;

  void apply_config(const SessionConfig& config);

  rust::String add_torrent(const AddParams& params);
  void remove_torrent(rust::Str torrent, bool delete_files);
  void pause_torrent(rust::Str torrent);
  void resume_torrent(rust::Str torrent);
  void recheck_torrent(rust::Str torrent);
  void set_file_priorities(rust::Str torrent, rust::Slice<const std::uint8_t> priorities);
  void set_save_path(rust::Str torrent, rust::Str save_path);
  void rename_file(rust::Str torrent, std::uint32_t index, rust::Str path);
  void add_tracker(rust::Str torrent, rust::Str url);
  void connect_peer(rust::Str torrent, rust::Str ip, std::uint16_t port);
  rust::Vec<File> files(rust::Str torrent) const;
  rust::Vec<Status> statuses() const;

  std::size_t save_resume_all();
  void post_updates();
  void pause_session();
  bool wait_for_alert(std::int32_t ms);
  void pop_alerts(rust::Vec<Alert>& alerts, rust::Vec<Status>& statuses);

 private:
  const lt::torrent_handle& find(rust::Str torrent) const;
  // The name a torrent was added under, found through either of its hashes.
  std::string name_of(const lt::info_hash_t& hashes) const;
  void remember(const lt::info_hash_t& hashes, const std::string& name);
  void forget(const lt::info_hash_t& hashes);

  std::unique_ptr<lt::session> session_;
  // Torrents by name, for commands.
  std::map<std::string, lt::torrent_handle> torrents_;
  // Hex v1 and v2 hashes to names, for alerts. Entries stay until libtorrent
  // reports the torrent removed, so that alert can still be named.
  std::map<std::string, std::string> names_;
  // Magnet links to pause when their metadata arrives, by name.
  std::set<std::string> stop_at_metadata_;
  // Messages raised outside alert handling, reported with the next alerts.
  std::vector<std::string> notices_;
};

std::unique_ptr<Engine> new_engine(const SessionConfig& config);
rust::String source_id(const AddParams& params);
rust::Vec<std::uint8_t> create_torrent(rust::Str path, std::int32_t piece_size,
                                       rust::Slice<const rust::String> web_seeds);
rust::String libtorrent_version();

}  // namespace nunatak
