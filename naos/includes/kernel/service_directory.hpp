#pragma once

#include "freelibcxx/function_ref.hpp"
#include "freelibcxx/string.hpp"
#include "freelibcxx/vector.hpp"
#include "kernel/boot_dependency.hpp"
#include "kernel/capability.hpp"
#include "kernel/kobject.hpp"
#include "kernel/lock.hpp"
#include "kernel/mutex.hpp"
#include "kernel/types.hpp"
#include "naos/service_directory.hpp"

namespace task
{
struct process_t;
}
namespace naos::ipc
{
class invocation_state;
}

namespace service
{

inline constexpr char terminal_driver_factory_uri[] = NAOS_SERVICE_TERMINAL_DRIVER_FACTORY;
inline constexpr char input_ps2_uri[] = NAOS_SERVICE_INPUT_PS2;
inline constexpr char framebuffer_uri[] = NAOS_SERVICE_FRAMEBUFFER;
inline constexpr char boot_configset_uri[] = NAOS_SERVICE_BOOT_CONFIGSET;
inline constexpr char boot_launch_control_uri[] = NAOS_SERVICE_BOOT_LAUNCH_CONTROL;
inline constexpr char boot_root_image_uri[] = NAOS_SERVICE_BOOT_ROOT_IMAGE;
inline constexpr char system_status_uri[] = NAOS_SERVICE_SYSTEM_STATUS;
inline constexpr char system_info_uri[] = NAOS_SERVICE_SYSTEM_INFO;
inline constexpr char firmware_root_uri[] = NAOS_SERVICE_FIRMWARE_ROOT;
inline constexpr char pci_discovery_uri[] = NAOS_SERVICE_PCI_DISCOVERY;
inline constexpr char acpi_fixed_hardware_uri[] = NAOS_SERVICE_ACPI_FIXED_HARDWARE;
inline constexpr char acpi_resource_authority_uri[] = NAOS_SERVICE_ACPI_RESOURCE_AUTHORITY;
inline constexpr char platform_pci_topology_uri[] = NAOS_SERVICE_PLATFORM_PCI_TOPOLOGY;
inline constexpr char platform_power_control_uri[] = NAOS_SERVICE_PLATFORM_POWER_CONTROL;
inline constexpr char pci_block_device_catalog_uri[] = NAOS_SERVICE_PCI_BLOCK_DEVICE_CATALOG;
inline constexpr char kernel_log_stream_uri[] = NAOS_SERVICE_KERNEL_LOG_STREAM;
inline constexpr char kernel_log_uri[] = NAOS_SERVICE_KERNEL_LOG;
inline constexpr char memory_pressure_uri[] = "naos://kernel/memory/pressure";

class directory final : public kobject
{
  public:
    enum class grant_operation : u8
    {
        observe = 1,
        resolve = 2,
        connect = 3,
        listen = 4,
        register_service = 5
    };
    struct typed_grant
    {
        freelibcxx::string uri;
        grant_operation operation;
        u8 binding;
        na_uuid_t protocol_uuid;
        u64 min_revision;
        u64 max_revision;
        u64 features;
        u64 protocol_rights;
        u64 meta_rights;

        typed_grant(freelibcxx::string &&uri, grant_operation operation, u8 binding, na_uuid_t protocol_uuid,
                    u64 min_revision, u64 max_revision, u64 features, u64 protocol_rights, u64 meta_rights)
            : uri(std::move(uri))
            , operation(operation)
            , binding(binding)
            , protocol_uuid(protocol_uuid)
            , min_revision(min_revision)
            , max_revision(max_revision)
            , features(features)
            , protocol_rights(protocol_rights)
            , meta_rights(meta_rights)
        {
        }
    };
    struct publication_snapshot
    {
        u64 publication_id = 0;
        u8 kind = 0;
        u8 binding = 0;
        na_uuid_t protocol_uuid{};
        u64 revision = 0;
        u64 features = 0;
        process_id owner_pid = 0;
        u64 owner_instance = 0;
    };
    using watch_notify = void (*)(void *context, u64 token, void *cancel_context, const publication_snapshot &snapshot);
    using watch_cancel = void (*)(void *context, u64 token, void *cancel_context);

    directory();
    ~directory() override;

    /// Create a read-only locator view over selected kernel-published URIs.
    /// Views are backed by the boot-lifetime global directory and cannot
    /// register, unregister, listen, or enumerate services.
    static handle_t<directory> make_scoped_view(const handle_t<directory> &parent, const char *const *uris,
                                                u64 uri_count);
    static handle_t<directory> make_scoped_provider_view(const handle_t<directory> &parent, const char *const *uris,
                                                         u64 uri_count, const char *const *publish_uris,
                                                         u64 publish_uri_count);
    static handle_t<directory> make_typed_view(const handle_t<directory> &parent,
                                               freelibcxx::vector<typed_grant> &&grants);
    static handle_t<directory> make_boot_manager_view(const handle_t<directory> &parent);
    /// Create an isolated directory that its owner may populate without
    /// publishing entries into the global ServiceDirectory.
    static handle_t<directory> make_private_registry(u64 max_entries);

    static constexpr type_e type_of() { return type_e::service_directory; }

    bool capability_is_unique() const override { return false; }
    na_signal_t capability_signals() const override { return NA_SIGNAL_WRITABLE; }

    i64 register_service(const char *uri, u64 uri_size, capability::transfer_record &record, bool one_shot = false,
                         process_id owner = 0);
    i64 resolve_service(const char *uri, u64 uri_size, capability::transferred_resource &resource,
                        u64 expected_publication_id = 0);
    i64 unregister_service(const char *uri, u64 uri_size, process_id owner = 0);
    i64 listen_service(const char *uri, u64 uri_size, khandle send_endpoint, khandle descriptor, u64 max_pending,
                       process_id owner = 0);
    i64 connect_service(const char *uri, u64 uri_size, const na_uuid_t &expected_uuid, u64 requested_rights,
                        u64 requested_revision, u64 requested_features, ::task::process_t *caller,
                        capability::transferred_resource &client_resource, u64 &selected_revision,
                        u64 &selected_features, u64 expected_publication_id = 0);
    i64 inspect_publication(const char *uri, u64 uri_size, publication_snapshot &snapshot);
    i64 watch_publication(const char *uri, u64 uri_size, u64 observed_publication_id, process_id owner_pid,
                          void *context, watch_notify notify, watch_cancel cancel, publication_snapshot &snapshot,
                          bool &queued, naos::ipc::invocation_state &state, const handle_t<directory> &self,
                          bool scoped_view = false);
    void cancel_publication_watch(u64 watch_token);
    static void cancel_watch_from_invocation(void *context, u64 watch_token);
    i64 validate_expected_publication(const char *uri, u64 uri_size, u64 expected_publication_id);
    static bool is_canonical_uri(const char *uri, u64 length) { return valid_uri(uri, length); }
    i64 with_expected_publications(const freelibcxx::vector<boot::expected_dependency> &expected,
                                   freelibcxx::function_ref<i64()> commit);
    i64 validate_view_uri(const char *uri, u64 uri_size) const;
    bool allows_local_registration() const { return private_registry_; }
    bool is_typed_view() const { return typed_view_; }
    bool allows_provider_publish(const char *uri, u64 uri_size) const
    {
        return static_cast<bool>(view_parent_) && permits_publish(uri, uri_size);
    }
    i64 list_services(const char *prefix, u64 prefix_size, u64 offset, u64 requested_bytes,
                      freelibcxx::vector<byte> &records, u64 &next, u64 &count) const;
    void cleanup_owner(process_id owner);

  private:
    static constexpr u64 invalid_slot = ~u64{0};

    struct entry
    {
        freelibcxx::string uri;
        khandle object;
        capability::metadata metadata;
        bool one_shot;
        process_id owner;
        u64 publication_id;
        u64 order_previous = invalid_slot;
        u64 order_next = invalid_slot;
        bool in_use = true;

        entry(freelibcxx::string &&uri, khandle &&object, capability::metadata metadata, bool one_shot,
              process_id owner, u64 publication_id)
            : uri(std::move(uri))
            , object(std::move(object))
            , metadata(metadata)
            , one_shot(one_shot)
            , owner(owner)
            , publication_id(publication_id)
        {
        }
    };

    struct listener_entry
    {
        freelibcxx::string uri;
        khandle send_endpoint;
        khandle descriptor;
        u64 max_pending;
        process_id owner;
        u64 publication_id;
        u64 order_previous = invalid_slot;
        u64 order_next = invalid_slot;
        bool in_use = true;

        listener_entry(freelibcxx::string &&uri, khandle &&send_endpoint, khandle &&descriptor, u64 max_pending,
                       process_id owner, u64 publication_id)
            : uri(std::move(uri))
            , send_endpoint(std::move(send_endpoint))
            , descriptor(std::move(descriptor))
            , max_pending(max_pending)
            , owner(owner)
            , publication_id(publication_id)
        {
        }
    };

    struct uri_index_entry
    {
        u64 hash = 0;
        u64 slot = 0;
        u8 state = 0;
    };

    struct watch_entry
    {
        freelibcxx::string uri;
        u64 observed_publication_id;
        process_id owner_pid;
        u64 token;
        void *context;
        watch_notify notify;
        watch_cancel cancel;
        watch_entry *next = nullptr;
        watch_entry(freelibcxx::string &&uri, u64 observed, process_id owner_pid, u64 token, void *context,
                    watch_notify notify, watch_cancel cancel)
            : uri(std::move(uri))
            , observed_publication_id(observed)
            , owner_pid(owner_pid)
            , token(token)
            , context(context)
            , notify(notify)
            , cancel(cancel)
        {
        }
    };

    static bool valid_uri(const char *uri, u64 uri_size);
    static bool parent_permits_uri(const void *context, const char *uri, u64 uri_size);
    static bool parent_permits_publish_uri(const void *context, const char *uri, u64 uri_size);
    bool permits(const char *uri, u64 uri_size) const;
    bool permits_publish(const char *uri, u64 uri_size) const;
    const typed_grant *find_grant(const char *uri, u64 uri_size, grant_operation operation) const;
    i64 resolve_service_inner(const char *uri, u64 uri_size, capability::transferred_resource &resource,
                              bool scoped_view, u64 expected_publication_id, const typed_grant *limit = nullptr);
    i64 connect_service_inner(const char *uri, u64 uri_size, const na_uuid_t &expected_uuid, u64 requested_rights,
                              u64 requested_revision, u64 requested_features, task::process_t *caller,
                              capability::transferred_resource &client_resource, u64 &selected_revision,
                              u64 &selected_features, bool scoped_view, u64 expected_publication_id,
                              const typed_grant *limit = nullptr);
    i64 inspect_publication_synced(const char *uri, u64 uri_size, publication_snapshot &snapshot, bool scoped_view);
    i64 inspect_publication_inner(const char *uri, u64 uri_size, publication_snapshot &snapshot, bool scoped_view);
    i64 find_locked(const char *uri, u64 uri_size) const;
    i64 find_listener_locked(const char *uri, u64 uri_size) const;
    static u64 hash_uri(const char *uri, u64 uri_size);
    bool ensure_entry_uri_index_capacity(u64 required_count);
    bool ensure_listener_uri_index_capacity(u64 required_count);
    bool insert_entry_uri_index_locked(u64 slot);
    bool insert_listener_uri_index_locked(u64 slot);
    void remove_entry_uri_index_locked(u64 slot, bool reusable_slot = true);
    void remove_listener_uri_index_locked(u64 slot, bool reusable_slot = true);
    void link_entry_slot_locked(u64 slot);
    void unlink_entry_slot_locked(u64 slot, bool reusable_slot = true);
    void link_listener_slot_locked(u64 slot);
    void unlink_listener_slot_locked(u64 slot, bool reusable_slot = true);
    void release_entry(entry &value);
    void release_listener(listener_entry &value, bool peer_close_callback = false);
    static void listener_peer_closed_callback(void *context, u64 publication_id);
    void listener_peer_closed(u64 publication_id);
    void notify_publication_change(const char *uri, u64 uri_size);

    mutable lock::spinlock_t lock_;
    // Protects storage lifetime for entries_ and listeners_: every operation
    // that reads or mutates either vector holds this mutex, including lookups
    // and enumeration. Thus capacity growth can happen outside lock_ without
    // racing readers, while lock_ keeps the logical slot/index commit atomic.
    // Keep the lock order allocation_lock_ then lock_.
    mutable lock::mutex_t allocation_lock_;
    freelibcxx::vector<entry> entries_;
    // Open-addressed auxiliary indexes point into stable slots. URI bytes
    // remain authoritative in entries_; collisions use exact byte comparison.
    freelibcxx::vector<uri_index_entry> entry_uri_index_;
    u64 entry_uri_index_used_ = 0;
    freelibcxx::vector<u64> free_entry_slots_;
    freelibcxx::vector<listener_entry> listeners_;
    freelibcxx::vector<uri_index_entry> listener_uri_index_;
    u64 listener_uri_index_used_ = 0;
    freelibcxx::vector<u64> free_listener_slots_;
    u64 entry_head_ = invalid_slot;
    u64 entry_tail_ = invalid_slot;
    u64 entry_count_ = 0;
    u64 listener_head_ = invalid_slot;
    u64 listener_tail_ = invalid_slot;
    u64 listener_count_ = 0;
    watch_entry *watchers_ = nullptr;
    handle_t<directory> view_parent_;
    freelibcxx::vector<freelibcxx::string> view_uris_;
    freelibcxx::vector<freelibcxx::string> view_publish_uris_;
    freelibcxx::vector<typed_grant> view_grants_;
    bool typed_view_ = false;
    bool boot_manager_view_ = false;
    bool private_registry_ = false;
    u64 private_registry_entry_limit_ = 0;
    u64 next_publication_id_ = 1;
    u64 next_watch_token_ = 1;
};

handle_t<directory> get_global_service_directory();
void set_global_service_directory(handle_t<directory> directory);
i64 register_kernel_service(const char *uri, u64 uri_size, khandle object, capability::metadata meta,
                            bool one_shot = false);

} // namespace service
