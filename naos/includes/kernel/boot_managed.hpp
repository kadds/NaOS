#pragma once

#include "kernel/capability.hpp"
#include "kernel/mm/data_plane.hpp"
#include "kernel/service_directory.hpp"
#include "kernel/task.hpp"

namespace boot
{
struct bootstrap_resources
{
    const capability::transferred_resource *root = nullptr;
    const capability::transferred_resource *cwd = nullptr;
    const capability::transferred_resource *stdin_stream = nullptr;
    const capability::transferred_resource *stdout_stream = nullptr;
    const capability::transferred_resource *stderr_stream = nullptr;
};

struct fixed_stdio
{
    capability::transferred_resource eof;
    capability::transferred_resource klog;
};

na_status_t choose_stdio(u8 stdin_source, u8 stdout_source, u8 stderr_source, const bootstrap_resources &inherited,
                         fixed_stdio &owned, bootstrap_resources &result);

na_status_t decode_arguments(const char *path, const capability::transferred_resource &encoded,
                             task::process_args_ptr &result);
na_status_t install_managed_bootstrap(task::process_t &process, handle_t<service::directory> view,
                                      u64 directory_protocol_rights, u64 directory_meta_rights,
                                      const bootstrap_resources &resources);
handle_t<naos::data_plane::memory_object> make_boot_interpreter_image();
i64 decode_dependencies(const u8 *data, u64 bytes, u32 count, freelibcxx::vector<expected_dependency> &expected,
                        bool stage = false);
i64 bind_dependencies(task::process_t &process, freelibcxx::vector<expected_dependency> &&expected);
u64 expected_publication(const task::process_t *process, const char *uri, u64 uri_size);
na_status_t prepare_early_role(u8 role, task::process_t &owner, const capability::transferred_resource &arguments,
                               const bootstrap_resources &resources,
                               freelibcxx::vector<service::directory::typed_grant> &&grants, bool derive_views,
                               bool allow_process_spawn, task::process_t *&child);
void release_early_role(u8 role, process_id pid);
} // namespace boot
