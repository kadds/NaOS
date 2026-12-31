#pragma once
#include "arch/task.hpp"
#include "freelibcxx/bit_set.hpp"
#include "freelibcxx/linked_list.hpp"
#include "freelibcxx/vector.hpp"
#include "kernel/common.hpp"
#include "kernel/log.hpp"
#include "lock.hpp"
#include "naos/abi.h"
#include "types.hpp"
#include "wait.hpp"
namespace task
{
struct thread_t;
struct process_t;

using signal_num_t = u8;
inline constexpr u64 max_signal_count = 64;

namespace signal
{
enum signal : signal_num_t
{
    sighup = 1,
    sigint,
    sigquit,
    sigill,
    sigtrap,
    sigabrt,
    sigbus,
    sigfpe,
    sigkill,
    siguser1,
    sigsegv,
    siguser2,
    sigpipe,
    sigalarm,
    sigterm,
    sigstkflt,
    sigchild,
    sigcout,
    sigstop,
    signone1,
    signone2,
    signone3,
    signone4,
    signone5,
    sigwinch = 28,
    sigio = 29,
    sigpower = 30,
    siglimit = 31,
};

enum class default_action : u8
{
    ignore,
    terminate,
    core_dump,
    stop,
    continue_process,
};

constexpr default_action default_action_for(signal_num_t num) noexcept
{
    switch (num)
    {
        case sigkill:
        case sighup:
        case sigint:
        case sigquit:
        case sigfpe:
        case siguser1:
        case siguser2:
        case sigpipe:
        case sigalarm:
        case sigterm:
            return default_action::terminate;
        case sigill:
        case sigtrap:
        case sigabrt:
        case sigbus:
        case sigsegv:
        case sigstkflt:
            return default_action::core_dump;
        case sigcout:
            return default_action::continue_process;
        case sigstop:
        case signone1:
        case signone2:
        case signone3:
            return default_action::stop;
        default:
            return default_action::ignore;
    }
}

inline constexpr signal sigcont = sigcout;
inline constexpr signal sigtstp = signone1;
inline constexpr signal sigttin = signone2;
inline constexpr signal sigttou = signone3;
} // namespace signal

struct signal_set_t
{
    freelibcxx::bit_set_inplace<max_signal_count> map;
    signal_set_t(u64 mask)
        : map(mask)
    {
    }
    signal_set_t() {}
    signal_set_t &operator+=(signal_num_t num)
    {
        map.set_bit(num);
        return *this;
    };

    signal_set_t &operator-=(signal_num_t num)
    {
        map.reset_bit(num);
        return *this;
    };

    bool operator[](u64 index) { return map.get_bit(index); }
    freelibcxx::bit_set_inplace<max_signal_count> &operator()() { return map; }

    u64 get() { return *map.get_ptr(); }
    void set(u64 mask) { map.set_to(mask); }
};

struct signal_mask_t
{
  private:
    signal_set_t block_bitmap, ignore_bitmap, def_bitmap;

  public:
    signal_mask_t()
    {
        block_bitmap().reset_all();
        ignore_bitmap().reset_all();
        def_bitmap().reset_all();
    }

    signal_set_t &get_block_set() { return block_bitmap; }

    signal_set_t &get_ignore_set() { return ignore_bitmap; }

    signal_set_t &get_valid_set() { return def_bitmap; }

    /// mask signal from [start, start + count) set to mask
    ///
    /// \param start signal number start
    /// \param count signal number start to start + count
    /// \param mask set or clear signal mask
    void block(signal_num_t start, signal_num_t count, bool mask)
    {
        kassert(static_cast<u64>(start) + count <= max_signal_count, "mask signal number out of range.");
        if (mask)
            block_bitmap().set_all(start, count);
        else
            block_bitmap().reset_all(start, count);
    }

    void ignore(signal_num_t start, signal_num_t count, bool mask)
    {
        kassert(static_cast<u64>(start) + count <= max_signal_count, "mask signal number out of range.");
        if (mask)
            ignore_bitmap().set_all(start, count);
        else
            ignore_bitmap().reset_all(start, count);
    }

    void valid(signal_num_t start, signal_num_t count, bool mask)
    {
        kassert(static_cast<u64>(start) + count <= max_signal_count, "mask signal number out of range.");
        if (mask)
            def_bitmap().set_all(start, count);
        else
            def_bitmap().reset_all(start, count);
    }

    bool is_ignore(signal_num_t num) { return ignore_bitmap[num]; }
    bool is_block(signal_num_t num) { return block_bitmap[num]; }
    bool is_valid(signal_num_t num) { return def_bitmap[num]; }

    bool is_ignored_or_blocked(signal_num_t num) { return is_ignore(num) || is_block(num); }
};

struct signal_info_t
{
    i64 number;
    i64 error;
    i64 code;
    process_id pid;
    thread_id tid;
    i64 status;
    signal_info_t() {}
    signal_info_t(i64 number, i64 error, i64 code, process_id pid, thread_id tid, i64 status)
        : number(number)
        , error(error)
        , code(code)
        , pid(pid)
        , tid(tid)
        , status(status)
    {
    }
};

using signal_action_t = na_signal_action_t;

typedef void (*signal_func_t)(process_t *, signal_info_t *info);

extern signal_func_t default_signal_handler[];
signal_func_t default_signal_handler_for(signal_num_t num);

namespace sig_action_flag_t
{
enum sig_action_flag_t : flag_t
{
    info = 1,
};
} // namespace sig_action_flag_t

bool sig_condition(u64 data);

struct signal_pack_t
{
  private:
    signal_mask_t masks;
    lock::spinlock_t lock;
    signal_action_t actions[max_signal_count]{};

    /// 32 - 63
    freelibcxx::linked_list<signal_info_t> events;
    std::atomic<u32> pending_count{0};

    task::wait_queue_t wait_queue;

  public:
    signal_pack_t()
        : events(memory::KernelAllocatorV)
    {
    }

    void send(process_t *to, signal_num_t num, i64 error, i64 code, i64 status);

    bool get_action(signal_num_t num, signal_action_t &action);
    void set_action(signal_num_t num, const signal_action_t &action);
    bool set_action_and_disposition(signal_num_t num, const signal_action_t &action,
                                    signal_action_t *previous = nullptr);
    bool take_pending(u64 blocked_mask, signal_info_t &info, signal_action_t &action);
    void reset_action(signal_num_t num);
    void reset_action_and_disposition(signal_num_t num);
    void process_masks(u64 &valid, u64 &ignore);
    void update_process_masks(int operation, bool update_valid, u64 valid, bool update_ignore, u64 ignore);
    bool has_unblocked_pending(u64 blocked_mask);
    bool has_pending_matching(u64 mask);
    bool take_pending_matching(u64 mask, signal_info_t &info);
    wait_result wait_for_matching(u64 mask);
    void reset_for_exec();
    void inherit_fork_from(signal_pack_t &other);

    void inherit_mask_from(signal_pack_t &other);

    bool is_ignored_or_blocked(signal_num_t num);
    bool is_ignored(signal_num_t num);

    freelibcxx::linked_list<signal_info_t> &get_events() { return events; }

    void wait(signal_info_t *info);
};

/// Queue a signal for every live process in a process group. The return value
/// is the number of matching processes, or a negative kernel errno.
i64 send_signal_to_process_group(group_id process_group, signal_num_t num, i64 error = 0, i64 code = 0, i64 status = 0);

} // namespace task
