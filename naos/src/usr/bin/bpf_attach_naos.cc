#include "bpf_attach.hpp"
#include "bpf_event.h"
#include "bpf_program.h"
#include "observation.hpp"
#include <errno.h>
#include <fcntl.h>
#include <naos/generated/system/MemoryObject_client.hpp>
#include <naos/observation.hpp>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

namespace
{
using namespace nao::observation;

struct alignas(8) attach_start_v1
{
    uint64_t agent_module;
    uint64_t bpf_object;
    uint64_t event_reader;
    uint64_t result_channel;
    uint32_t version;
    uint32_t size;
    uint64_t agent_size;
    uint64_t bpf_size;
    uint32_t section_len;
    uint32_t flags;
    char section[64];
};

struct wire_header
{
    uint16_t version, kind;
    uint32_t size;
};

struct wire_counters
{
    uint64_t lost, filtered, dropped, delivered;
};

struct wire_result
{
    naos_bpf_event_v1 event;
    uint64_t value;
};

struct wire_frame
{
    wire_header h;
    uint8_t payload[40 + 16 * sizeof(wire_result)];
};
static_assert(sizeof(wire_frame) == 1200);

uint64_t now_ns()
{
    timespec ts{};
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return static_cast<uint64_t>(ts.tv_sec) * 1'000'000'000ULL + static_cast<uint64_t>(ts.tv_nsec);
}

bool create_sealed_mobj(const uint8_t *data, size_t size, uint64_t create_flags, nao::handle &out_mobj)
{
    na_handle_t raw = NA_HANDLE_INVALID;
    if (_na_memory_create(size, create_flags, &raw) != NA_STATUS_OK || raw == NA_HANDLE_INVALID)
        return false;
    nao::handle mobj(raw);
    na_memory_map_frame_t map{};
    map.struct_size = sizeof(map);
    map.flags = NA_MEMORY_MAP_READ | NA_MEMORY_MAP_WRITE | NA_MEMORY_MAP_SHARED;
    map.object = mobj.get();
    map.pager = NA_HANDLE_INVALID;
    map.length = size;
    if (_na_memory_map(&map) != NA_STATUS_OK || map.address == 0)
        return false;
    memcpy(reinterpret_cast<void *>(map.address + map.data_offset), data, size);
    na_memory_unmap_frame_t unmap{};
    unmap.struct_size = sizeof(unmap);
    unmap.address = map.address;
    unmap.length = size;
    (void)_na_memory_unmap(&unmap);

    namespace mproto = naos::system::MemoryObject;
    mproto::seal_response reply{};
    if (call<mproto::client>(mobj, &mproto::client::submit_seal, &mproto::client::take_seal, mproto::seal_request{},
                             reply) != 0)
        return false;
    out_mobj = std::move(mobj);
    return true;
}

bool lookup_symbol(symbol_image &image, const char *name, uint64_t &file_offset, uint64_t &elf_address)
{
    const auto *key = reinterpret_cast<const uint8_t *>(name);
    const size_t length = strlen(name);
    uint64_t count = 0;
    if (image.api->function_count(image.index, key, length, &count).error || count != 1)
        return false;
    naos_symbols_symbol_info_t info{};
    info.struct_size = sizeof(info);
    auto candidate = image.api->function_candidate;
    auto sizes = candidate(image.index, key, length, 0, &info, nullptr, 0, nullptr, 0);
    if (sizes.error != NAOS_SYMBOLS_BUFFER_TOO_SMALL)
        return false;
    auto *raw = static_cast<uint8_t *>(malloc(sizes.required_raw_name));
    auto *display = static_cast<uint8_t *>(malloc(sizes.required_display_name));
    const bool ok = raw && display &&
                    !candidate(image.index, key, length, 0, &info, raw, sizes.required_raw_name, display,
                               sizes.required_display_name)
                         .error;
    free(raw);
    free(display);
    if (ok)
    {
        file_offset = info.file_offset;
        elf_address = info.elf_address;
    }
    return ok;
}

int snapshot_find_mapping(const nao::handle &view, uint64_t instance, symbol_image &image, const char *func_name,
                          bpf::probe &out_probe)
{
    process::snapshot_images_response header{};
    nao::handle snap;
    int err = capture(view, header, snap);
    if (err)
        return err;
    if (header.instance_id != instance || !header.count || header.count > 128)
        return NA_STATUS_INVALID_MESSAGE;
    bool found = false;
    for (uint32_t cursor = 0; cursor < header.count;)
    {
        images::read_page_response page{};
        err = read_page(snap, cursor, page.entries_storage.size(), page);
        if (err)
            return err;
        cursor = page.next_cursor;
        for (uint32_t i = 0; i < page.entries.count; ++i)
        {
            const auto &entry = page.entries.data[i];
            if (entry.source != 2 || !entry.build_id_size || entry.build_id_size > sizeof(image.identity))
                continue;
            if (!image.index)
            {
                image.identity_size = entry.build_id_size;
                memcpy(image.identity, entry.build_id.data(), image.identity_size);
                auto st = image.try_identity();
                if (st == NAOS_SYMBOLS_IDENTITY_MISMATCH)
                    continue;
                if (st || !lookup_symbol(image, func_name, out_probe.offset, out_probe.elf_address))
                    return NA_STATUS_INVALID_ARGUMENT;
            }
            if (image.identity_size != entry.build_id_size ||
                memcmp(image.identity, entry.build_id.data(), image.identity_size) != 0)
                continue;
            bpf::executable map{instance,
                                header.exec_generation,
                                header.mapping_generation,
                                entry.mapping_id,
                                entry.file_start,
                                entry.file_offset,
                                entry.file_bytes,
                                entry.load_bias,
                                entry.build_id_size,
                                {}};
            memcpy(map.build_id, image.identity, image.identity_size);
            bpf::probe candidate{map, out_probe.offset, out_probe.elf_address};
            uint64_t addr = 0;
            if (!candidate.resolve(map, addr))
                continue;
            if (found)
                return NA_STATUS_INVALID_ARGUMENT;
            out_probe = candidate;
            found = true;
        }
    }
    return found ? 0 : NA_STATUS_INVALID_ARGUMENT;
}

bool recv_frame(na_handle_t epoll, na_handle_t ch, wire_frame &out, uint64_t timeout_ms, bool &timed_out)
{
    timed_out = false;
    const uint64_t deadline = now_ns() + timeout_ms * 1'000'000ULL;
    for (;;)
    {
        na_channel_receive_frame_t r{};
        r.struct_size = sizeof(r);
        r.bytes = reinterpret_cast<uint64_t>(&out);
        r.byte_capacity = sizeof(out);
        na_status_t st = _na_channel_receive(ch, &r);
        if (st == NA_STATUS_OK)
        {
            if (r.responder != NA_HANDLE_INVALID)
                _na_handle_close(r.responder);
            if (r.actual_bytes < sizeof(wire_header) || r.actual_bytes > sizeof(out) || out.h.version != 1 ||
                out.h.size != r.actual_bytes)
                return false;
            if (out.h.kind == 2 && r.actual_bytes > 12 && r.actual_bytes <= 268)
            {
                uint32_t stage = 0;
                memcpy(&stage, out.payload, 4);
                fprintf(stderr, "agent error stage=%u: %.*s\n", stage, int(r.actual_bytes - 12), out.payload + 4);
                return false;
            }
            return true;
        }
        if (st != NA_STATUS_WOULD_BLOCK)
            return false;
        const uint64_t cur = now_ns();
        if (cur >= deadline)
        {
            timed_out = true;
            return false;
        }
        na_epoll_event_t ev{};
        uint64_t actual = 0;
        struct timespec abs_deadline{};
        abs_deadline.tv_sec = static_cast<time_t>(deadline / 1'000'000'000ULL);
        abs_deadline.tv_nsec = static_cast<long>(deadline % 1'000'000'000ULL);
        na_status_t wst = _na_epoll_wait(epoll, &ev, 1, &actual, &abs_deadline);
        if (wst == NA_STATUS_WAIT_TIMED_OUT)
        {
            timed_out = true;
            return false;
        }
        if (wst != NA_STATUS_OK)
            return false;
    }
}

bool send_stop(na_handle_t ch)
{
    const wire_header stop{1, 4, 8};
    na_channel_send_frame_t s{};
    s.struct_size = sizeof(s);
    s.bytes = reinterpret_cast<uint64_t>(&stop);
    s.byte_count = sizeof(stop);
    return _na_channel_send(ch, &s) == NA_STATUS_OK;
}
} // namespace

int bpf_attach_naos(uint64_t pid, const char *symbol, const char *program_path, const char *section_name,
                    uint64_t duration_ms, const char *debug_path, const char *agent_path)
{
    setvbuf(stderr, nullptr, _IONBF, 0);
    if (!pid || !symbol || !program_path || !section_name || !section_name[0] || strlen(section_name) >= 64)
    {
        fprintf(stderr, "bpf attach: invalid arguments\n");
        return 2;
    }
    const char *sep = strchr(symbol, '!');
    if (!sep || sep == symbol || !sep[1] || sep - symbol > 4095)
    {
        fprintf(stderr, "bpf attach: symbol must be ELF!FUNCTION\n");
        return 2;
    }
    if (!agent_path)
        agent_path = "/lib/libnaos_bpf_agent.so";

    // 1. Offline pre-verify BPF program before touching target.
    input_file bpf_file, agent_file;
    if (!bpf_file.read_file(program_path, 1 << 20))
    {
        fprintf(stderr, "bpf attach: cannot read program %s\n", program_path);
        return 1;
    }
    const uint8_t *bpf_bytes = bpf_file.data;
    const size_t bpf_size = bpf_file.size;
    size_t prog_off = 0, prog_count = 0, bad_pc = SIZE_MAX;
    if (const char *verr = naos_bpf_program(bpf_bytes, bpf_size, section_name, &prog_off, &prog_count, &bad_pc))
    {
        fprintf(stderr, "bpf attach: verify failed: %s\n", verr);
        return 1;
    }

    if (!agent_file.read_file(agent_path, 16 << 20))
    {
        fprintf(stderr, "bpf attach: cannot read agent %s\n", agent_path);
        return 1;
    }
    const uint8_t *agent_bytes = agent_file.data;
    const size_t agent_size = agent_file.size;

    nao::handle bpf_mobj, agent_mobj;
    const bool sealed_ok = create_sealed_mobj(bpf_bytes, bpf_size, NA_MEMORY_FLAG_SEALABLE, bpf_mobj) &&
                           create_sealed_mobj(agent_bytes, agent_size,
                                              NA_MEMORY_FLAG_SEALABLE | NA_MEMORY_FLAG_LOADER_IMAGE, agent_mobj);
    if (!sealed_ok)
    {
        fprintf(stderr, "bpf attach: failed to create sealed MemoryObjects (bpf=%zu agent=%zu)\n", bpf_size,
                agent_size);
        fflush(stderr);
        return 1;
    }

    // 2. Claim attach view from ProcessObservation.
    nao::handle root, view;
    int err = nao::observation::open(root);
    if (!err)
        err = claim_attach(root, pid, view);
    if (err)
    {
        fprintf(stderr, "bpf attach: attach lease unavailable for pid %llu (error %d)\n",
                (unsigned long long)pid, err);
        return 1;
    }

    // 3. Resolve target function and resident ld-naos attach entry.
    char target_elf[4096]{};
    memcpy(target_elf, symbol, sep - symbol);
    symbol_image target_img;
    if (!target_img.load_files(target_elf, debug_path, false))
        return 1;
    bpf::probe selected{};
    err = snapshot_find_mapping(view, pid, target_img, sep + 1, selected);
    if (err)
    {
        fprintf(stderr, "bpf attach: failed to resolve %s (error %d)\n", symbol, err);
        return 1;
    }

    symbol_image loader_img;
    if (!loader_img.load_files("/bin/ld-naos", nullptr, false))
        return 1;
    bpf::probe loader_entry{};
    err = snapshot_find_mapping(view, pid, loader_img, "__naos_loader_attach_entry", loader_entry);
    if (err)
    {
        fprintf(stderr, "bpf attach: target does not have resident /bin/ld-naos attach entry (error %d)\n", err);
        return 1;
    }
    uint64_t loader_entry_pc = 0;
    if (!loader_entry.resolve(loader_entry.image, loader_entry_pc))
    {
        fprintf(stderr, "bpf attach: failed to resolve loader_entry_pc\n");
        fflush(stderr);
        return 1;
    }

    const uint64_t exec_gen = selected.image.exec_generation;

    // 4. Open DebugSession + take EventReader.
    nao::handle debug_sess, ev_reader;
    const uint64_t lease_ns = (duration_ms + 5000) * 1'000'000ULL;
    err = open_debug(view, exec_gen, 256, lease_ns, debug_sess);
    if (!err)
        err = take_event_reader(debug_sess, ev_reader);
    if (err)
    {
        fprintf(stderr, "bpf attach: open_debug/take_event_reader failed (error %d)\n", err);
        return 1;
    }

    // 5. Reserve auxiliary stack + TCB + AttachStartV1 in target AddressSpace.
    nao::handle space, aux_region;
    uint64_t aux_base = 0;
    constexpr uint64_t aux_size = 65536;
    err = open_address_space(view, exec_gen, space);
    if (!err)
        err = reserve_region(space, aux_size, 4096, aux_region, aux_base);
    if (err)
    {
        fprintf(stderr, "bpf attach: reserve_region failed (error %d)\n", err);
        return 1;
    }

    attach_start_v1 start_args{};
    start_args.version = 1;
    start_args.size = sizeof(start_args);
    start_args.agent_size = agent_size;
    start_args.bpf_size = bpf_size;
    start_args.section_len = static_cast<uint32_t>(strlen(section_name) + 1);
    memcpy(start_args.section, section_name, start_args.section_len);

    const uint64_t tp = aux_base + 4096;
    const uint64_t stack_top = aux_base + aux_size;
    err = region_write(aux_region, 0, reinterpret_cast<const uint8_t *>(&start_args), sizeof(start_args));
    if (!err)
        err = region_write(aux_region, 4096, reinterpret_cast<const uint8_t *>(&tp), sizeof(tp));
    if (err)
    {
        fprintf(stderr, "bpf attach: region_write failed (error %d)\n", err);
        return 1;
    }

    // 6. Create result channel pair & prepare + start managed auxiliary thread.
    na_handle_t ch_a = NA_HANDLE_INVALID, ch_b = NA_HANDLE_INVALID;
    na_status_t ch_st = _na_channel_create(nullptr, &ch_a, &ch_b);
    if (ch_st != NA_STATUS_OK)
    {
        fprintf(stderr, "bpf attach: channel_create failed status=%u\n", ch_st);
        fflush(stderr);
        return 1;
    }
    nao::handle ch_cli(ch_a);
    nao::handle ch_agent(ch_b);

    nao::handle managed_thd;
    err = prepare_thread(view, exec_gen, loader_entry_pc, stack_top, tp, aux_base, agent_mobj.get(), bpf_mobj.get(),
                         ev_reader.release(), ch_agent.release(), managed_thd);
    if (err)
    {
        fprintf(stderr, "bpf attach: prepare_thread failed (error %d)\n", err);
        return 1;
    }
    uint64_t aux_tid = 0;
    err = thread_start(managed_thd, aux_tid);
    if (err)
    {
        fprintf(stderr, "bpf attach: thread_start failed (error %d)\n", err);
        return 1;
    }

    // 7. Wait for READY from the in-target agent.
    na_handle_t ep_raw = NA_HANDLE_INVALID;
    na_status_t ep_st = _na_epoll_create(&ep_raw);
    if (ep_st != NA_STATUS_OK)
    {
        fprintf(stderr, "bpf attach: epoll_create failed status=%u\n", ep_st);
        fflush(stderr);
        return 1;
    }
    nao::handle epoll(ep_raw);
    na_epoll_event_t ev{};
    ev.events = NA_EPOLL_EVENT_READABLE | NA_EPOLL_EVENT_HANGUP | NA_EPOLL_EVENT_ERROR;
    ev.data = 1;
    (void)_na_epoll_ctl(epoll.get(), NA_EPOLL_CTL_ADD, ch_cli.get(), &ev);

    wire_frame msg{};
    bool timed_out = false;
    if (!recv_frame(epoll.get(), ch_cli.get(), msg, 3000, timed_out) || msg.h.kind != 1 || msg.h.size != 12)
    {
        mthread::status_response st{};
        (void)thread_status(managed_thd, st);
        fprintf(stderr, "bpf attach: agent did not become READY (timeout=%d kind=%u thd_state=%u thd_exit=%lld)\n",
                timed_out, msg.h.kind, st.state, (long long)st.exit_code);
        (void)thread_stop(managed_thd);
        (void)detach_debug(debug_sess);
        return 1;
    }

    // 8. Re-snapshot and verify mapping before installing hardware execution breakpoint.
    bpf::probe verified{};
    symbol_image verify_img;
    if (!verify_img.load_files(target_elf, debug_path, false) ||
        snapshot_find_mapping(view, pid, verify_img, sep + 1, verified) != 0)
    {
        fprintf(stderr, "bpf attach: target mapping changed before breakpoint commit\n");
        (void)send_stop(ch_cli.get());
        (void)detach_debug(debug_sess);
        return 1;
    }
    uint64_t bp_pc = 0;
    if (!selected.resolve(verified.image, bp_pc))
    {
        fprintf(stderr, "bpf attach: target mapping mismatch at commit\n");
        (void)send_stop(ch_cli.get());
        (void)detach_debug(debug_sess);
        return 1;
    }

    debug::add_exec_breakpoint_request bp_req{};
    bp_req.exec_generation = verified.image.exec_generation;
    bp_req.mapping_generation = verified.image.mapping_generation;
    bp_req.mapping_id = verified.image.mapping_id;
    bp_req.build_id_size = static_cast<uint8_t>(verified.image.id_size);
    memcpy(bp_req.build_id.data(), verified.image.build_id, verified.image.id_size);
    bp_req.file_offset = selected.offset;
    bp_req.tid = 0;

    uint64_t bp_id = 0;
    err = add_exec_breakpoint(debug_sess, bp_req, bp_id);
    if (err)
    {
        fprintf(stderr, "bpf attach: add_exec_breakpoint failed (error %d)\n", err);
        (void)send_stop(ch_cli.get());
        (void)detach_debug(debug_sess);
        return 1;
    }

    printf("attached pid=%llu tid=%llu bp=%llu pc=0x%llx\n", (unsigned long long)pid, (unsigned long long)aux_tid,
           (unsigned long long)bp_id, (unsigned long long)bp_pc);
    fflush(stdout);

    // 9. Collect RESULT_BATCH frames until duration expires, then detach and drain DONE.
    const uint64_t end_ns = now_ns() + duration_ms * 1'000'000ULL;
    bool stopped = false;
    bool got_done = false;
    while (!got_done)
    {
        uint64_t wait_ms = 2000;
        if (!stopped)
        {
            const uint64_t cur = now_ns();
            if (cur >= end_ns)
            {
                (void)remove_breakpoint(debug_sess, bp_id);
                (void)detach_debug(debug_sess);
                (void)send_stop(ch_cli.get());
                stopped = true;
            }
            else
            {
                wait_ms = (end_ns - cur + 999'999ULL) / 1'000'000ULL;
            }
        }
        if (!recv_frame(epoll.get(), ch_cli.get(), msg, wait_ms, timed_out))
        {
            if (timed_out && !stopped)
            {
                (void)remove_breakpoint(debug_sess, bp_id);
                (void)detach_debug(debug_sess);
                (void)send_stop(ch_cli.get());
                stopped = true;
                continue;
            }
            break;
        }
        if (msg.h.kind == 3 && msg.h.size > 48 && (msg.h.size - 48) % sizeof(wire_result) == 0)
        {
            const size_t n = (msg.h.size - 48) / sizeof(wire_result);
            for (size_t i = 0; i < n; ++i)
            {
                wire_result row{};
                memcpy(&row, msg.payload + 40 + i * sizeof(wire_result), sizeof(row));
                printf("hit seq=%llu tid=%llu cpu=%u pc=0x%llx value=%llu\n", (unsigned long long)row.event.sequence,
                       (unsigned long long)row.event.tid, row.event.cpu, (unsigned long long)row.event.entry,
                       (unsigned long long)row.value);
            }
            fflush(stdout);
        }
        else if (msg.h.kind == 5 && msg.h.size == 40)
        {
            wire_counters c{};
            memcpy(&c, msg.payload, sizeof(c));
            printf("done delivered=%llu filtered=%llu kernel_dropped=%llu output_dropped=%llu\n",
                   (unsigned long long)c.delivered, (unsigned long long)c.filtered, (unsigned long long)c.lost,
                   (unsigned long long)c.dropped);
            fflush(stdout);
            got_done = true;
        }
    }

    if (!stopped)
    {
        (void)remove_breakpoint(debug_sess, bp_id);
        (void)detach_debug(debug_sess);
        (void)send_stop(ch_cli.get());
    }

    // 10. Wait boundedly for managed auxiliary thread to exit before releasing aux_region.
    mthread::status_response final_st{};
    for (int i = 0; i < 200; ++i)
    {
        if (thread_status(managed_thd, final_st) == 0 && final_st.state >= 2)
            break;
        usleep(10'000);
    }
    if (!got_done)
    {
        debug::status_response dst{};
        (void)debug_status(debug_sess, dst);
        fprintf(stderr, "bpf attach: missing DONE (thd_state=%u thd_exit=%lld dbg_state=%u hits=%llu dropped=%llu)\n",
                final_st.state, (long long)final_st.exit_code, dst.state, (unsigned long long)dst.hits,
                (unsigned long long)dst.dropped_hits);
    }
    return got_done ? 0 : 1;
}
