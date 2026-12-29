#include "kernel/terminal.hpp"
#include "freelibcxx/optional.hpp"
#include "freelibcxx/string.hpp"
#include "kernel/arch/mm.hpp"
#include "kernel/arch/paging.hpp"
#include "kernel/arch/video/vga/vga.hpp"
#include "kernel/clock.hpp"
#include "kernel/cmdline.hpp"
#include "kernel/common.hpp"
#include "kernel/dev/framebuffer.hpp"
#include "kernel/framebuffer.hpp"
#include "kernel/kernel.hpp"
#include "kernel/lock.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/kasan.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/mm/vm.hpp"
#include "kernel/timer.hpp"
#include "kernel/ucontext.hpp"
#include "kernel/wait.hpp"
#include <atomic>
#include <limits>

KLOG_MODULE(tty);
namespace term
{
minimal_terminal *early_terminal = nullptr;
terminal_manager *manager = nullptr;
std::atomic_bool use_stand_terminal = false;
std::atomic_bool framebuffer_user_writer = false;
std::atomic_bool framebuffer_user_enabled_state = true;
std::atomic_bool framebuffer_kernel_rendering = false;
task::wait_queue_t framebuffer_render_wait;
lock::spinlock_t flush_timer_lock;
timer::watcher_id flush_timer_watcher = timer::invalid_watcher_id;
bool panic_mode = false;

constexpr u8 default_bg_index = 0;
constexpr u8 default_fg_index = 7;

bool begin_kernel_framebuffer_render()
{
    if (framebuffer_user_writer.load(std::memory_order_acquire))
        return false;

    bool expected = false;
    if (!framebuffer_kernel_rendering.compare_exchange_strong(expected, true, std::memory_order_acq_rel))
        return false;

    if (framebuffer_user_writer.load(std::memory_order_acquire))
    {
        end_kernel_framebuffer_render();
        return false;
    }
    return true;
}

void end_kernel_framebuffer_render()
{
    framebuffer_kernel_rendering.store(false, std::memory_order_release);
    framebuffer_render_wait.do_wake_up();
}

constexpr static u32 color16[] = {0x000000, 0xAA0000, 0x00AA00, 0xAA5500, 0x0000AA, 0xAA00AA, 0x00AAAA, 0xAAAAAA,
                                  0x555555, 0xFF5555, 0x55FF55, 0xFFFF55, 0x5555FF, 0xFF55FF, 0x55FFFF, 0xFFFFFF};

bool parse_csi(escape_string_state &state)
{
    int val = state.num;
    auto &attr = state.attr;
    if (val == 0)
    {
        attr.additional_flags = 0;
        attr.removal_flags = std::numeric_limits<u32>::max();
        attr.flags = char_attribute::BG_DEFAULT | char_attribute::FG_DEFAULT;
    }
    else if (val == 1)
    {
        attr.additional_flags |= term_flags::BOLD;
    }
    else if (val == 3)
    {
        attr.additional_flags |= term_flags::ITALIC;
    }
    else if (val == 4)
    {
        attr.additional_flags |= term_flags::UNDERLINE;
    }
    else if (val == 5)
    {
        attr.additional_flags |= term_flags::BLINK;
    }
    else if (val == 7)
    {
        attr.additional_flags |= term_flags::REVERSE;
    }
    else if (val >= 30 && val <= 37)
    {
        attr.fg16 = val - 30;
        attr.flags |= char_attribute::FG16;
        attr.flags &= ~char_attribute::FG_DEFAULT;
    }
    else if (val >= 40 && val <= 47)
    {
        attr.bg16 = val - 40;
        attr.flags |= char_attribute::BG16;
        attr.flags &= ~char_attribute::BG_DEFAULT;
    }
    else if (val >= 90 && val <= 97)
    {
        attr.fg16 = val - 90 + 8;
        attr.flags |= char_attribute::FG16;
        attr.flags &= ~char_attribute::FG_DEFAULT;
    }
    else if (val >= 100 && val <= 107)
    {
        attr.bg16 = val - 100 + 8;
        attr.flags |= char_attribute::BG16;
        attr.flags &= ~char_attribute::BG_DEFAULT;
    }
    else if (val == 38)
    {
        ;
    }
    else if (val == 39)
    {
        attr.flags |= char_attribute::FG_DEFAULT;
    }
    else if (val == 48)
    {
    }
    else if (val == 49)
    {
        attr.flags |= char_attribute::BG_DEFAULT;
    }
    else if (val == 21)
    {
        attr.removal_flags |= term_flags::BOLD;
    }
    else if (val == 22)
    {
        attr.removal_flags |= term_flags::BOLD;
    }
    else if (val == 23)
    {
        attr.removal_flags |= term_flags::ITALIC;
    }
    else if (val == 24)
    {
        attr.removal_flags |= term_flags::UNDERLINE;
    }
    else if (val == 25)
    {
        attr.removal_flags |= term_flags::BLINK;
    }
    else if (val == 27)
    {
        attr.removal_flags |= term_flags::REVERSE;
    }
    else if (val == 51)
    {
        attr.additional_flags |= term_flags::FRAME;
    }
    else if (val == 54)
    {
        attr.removal_flags |= term_flags::FRAME;
    }
    else
    {
        state.num = 0;
        return false;
    }
    state.num = 0;
    return true;
}

freelibcxx::optional<freelibcxx::const_string_view> stream_parse_escape_state(escape_string_state &state,
                                                                              freelibcxx::const_string_view str)
{
    freelibcxx::const_string_view sv = str;

    // A completed CSI sequence may be immediately followed by another ESC
    // sequence (BusyBox commonly emits ESC[H ESC[J).  Keep the current SGR
    // attributes, but restart the parser for the new sequence.
    if (state.state == ascii_state::end && sv.size() > 0 && sv[0] == '\033')
        state.state = ascii_state::none;

    while (sv.size() > 0)
    {
        bool invalid = false;
        char ch = sv[0];
        if (state.state == ascii_state::none)
        {
            if (ch != '\033')
            {
                state.reset();
                return freelibcxx::nullopt;
            }
            state.state = ascii_state::esc;
        }
        else if (state.state == ascii_state::esc)
        {
            if (ch == '[')
            {
                state.state = ascii_state::csi_number;
            }
            else
            {
                state.reset();
                return freelibcxx::nullopt;
            }
        }
        else if (state.state == ascii_state::csi_number)
        {
            unsigned char pch = ch;
            if ((pch >= 0x40 && pch <= 0x7E) || ch == ':' || ch == ';')
            {
                state.state = ascii_state::csi_split;
                continue;
            }
            if (ch >= '0' && ch <= '9')
            {
                state.num = state.num * 10 + ch - '0';
            }
            else if (ch == '?' && state.num == 0)
            {
                state.private_mode = true;
            }
            else
            {
                invalid = true;
            }
        }
        else if (state.state == ascii_state::csi_split)
        {
            if (ch == ';' || ch == ':')
            {
                if (!parse_csi(state))
                {
                    // The parameter may belong to a non-SGR command such
                    // as ESC[999;999H.  Defer rejecting it until the final
                    // command byte is known.
                    state.state = ascii_state::csi_number;
                }
                else
                {
                    state.state = ascii_state::csi_number;
                }
            }
            else if (ch == 'm')
            {
                if (!parse_csi(state))
                {
                    invalid = true;
                }
                else
                {
                    state.state = ascii_state::end;
                    return sv.substr(1);
                }
            }
            else if (ch == 'A' || ch == 'B' || ch == 'C' || ch == 'D' || ch == 'F' || ch == 'G' || ch == 'H' ||
                     ch == 'J' || ch == 'K' || ch == 'f' || ch == 'h' || ch == 'l' || ch == 'n' || ch == 'r' ||
                     ch == 's' || ch == 'u')
            {
                state.command = ch;
                state.command_num = state.num;
                state.num = 0;
                state.state = ascii_state::end;
                return sv.substr(1);
            }
            else
            {
                invalid = true;
            }
        }
        else
        {
            break;
        }

        if (invalid)
        {
            state.reset();
            return freelibcxx::nullopt;
        }

        sv = sv.substr(1);
    }

    return freelibcxx::nullopt;
}

void minimal_terminal::make_state(minimal_term_char_t *prev_term_char, minimal_term_char_t *term_char,
                                  char32_t codepoint, char_attribute &attr)
{
    if (codepoint > 255)
    {
        codepoint = 255;
    }
    term_char->ch = codepoint;
    u8 color = 0x00;
    if (prev_term_char != nullptr)
    {
        term_char->flags = (prev_term_char->flags & ~(attr.removal_flags)) | attr.additional_flags;
        color = prev_term_char->color;
    }
    else if ((attr.flags & (~(char_attribute::FG_DEFAULT | char_attribute::BG_DEFAULT))) == 0)
    {
        attr.flags |= char_attribute::FG_DEFAULT | char_attribute::BG_DEFAULT;
    }

    if (attr.flags & char_attribute::FG_DEFAULT)
    {
        attr.fg16 = default_fg_index;
        attr.flags |= char_attribute::FG16;
    }

    if (attr.flags & char_attribute::FG16)
    {
        color = (color & 0xF0) | attr.fg16;
    }

    if (attr.flags & char_attribute::BG_DEFAULT)
    {
        attr.bg16 = default_bg_index;
        attr.flags |= char_attribute::BG16;
    }
    if (attr.flags & char_attribute::BG16)
    {
        color = (color & 0x0F) | attr.bg16 << 4;
    }
    term_char->color = color;
    // ignore 24bit color and bold/italic
}

fb::cell_t minimal_terminal::to_cell(minimal_term_char_t *term_char)
{
    if (term_char == nullptr)
    {
        fb::cell_t cell;
        cell.codepoint = 0;
        cell.flags = 0;
        cell.bg = color16[default_bg_index];
        cell.fg = color16[default_fg_index];
        return cell;
    }

    fb::cell_t cell;
    cell.codepoint = term_char->ch;
    cell.flags = term_char->flags;
    cell.bg = color16[(term_char->color & 0xF0) >> 4];
    cell.fg = color16[(term_char->color & 0x0F)];
    return cell;
}

freelibcxx::tuple<minimal_term_char_t *, int, int> minimal_terminal::previous_term_char(int row, int col)
{
    if (col == 0)
    {
        row--;
        col = max_element_for_line;
    }
    while (row >= 0)
    {
        if (term_char_cols_[row] == 0)
        {
            col = max_element_for_line;
            row--;
            continue;
        }
        if (term_char_cols_[row] < col)
        {
            col = term_char_cols_[row];
        }
        return freelibcxx::make_tuple(get_char(row, col - 1), row, col - 1);
    }
    return freelibcxx::make_tuple(nullptr, row, col);
}

fb::cell_t stand_terminal::to_cell(stand_term_char_t *term_char)
{
    if (term_char == nullptr)
    {
        fb::cell_t cell;
        cell.codepoint = 0;
        cell.flags = 0;
        cell.bg = color16[default_bg_index];
        cell.fg = color16[default_fg_index];
        return cell;
    }
    fb::cell_t cell;
    cell.codepoint = term_char->ch;
    cell.fg = term_char->get_fg();
    cell.bg = term_char->get_bg();
    cell.flags = term_char->get_flags();
    return cell;
}

void stand_terminal::make_state(stand_term_char_t *prev_term_char, stand_term_char_t *term_char, char32_t codepoint,
                                char_attribute &attr)
{
    u32 fg = 0;
    u32 bg = 0;
    term_char->ch = codepoint;

    if (prev_term_char != nullptr)
    {
        term_char->set_flags((prev_term_char->get_flags() & ~(attr.removal_flags)) | attr.additional_flags);
        fg = prev_term_char->get_fg();
        bg = prev_term_char->get_bg();
    }
    else if ((attr.flags & (~(char_attribute::FG_DEFAULT | char_attribute::BG_DEFAULT))) == 0)
    {
        attr.flags |= char_attribute::FG_DEFAULT | char_attribute::BG_DEFAULT;
    }

    if (attr.flags & char_attribute::FG_DEFAULT)
    {
        attr.fg16 = default_fg_index;
        attr.flags |= char_attribute::FG16;
    }

    if (attr.flags & char_attribute::FG16)
    {
        fg = color16[attr.fg16];
    }

    if (attr.flags & char_attribute::BG_DEFAULT)
    {
        attr.bg16 = default_bg_index;
        attr.flags |= char_attribute::BG16;
    }
    if (attr.flags & char_attribute::BG16)
    {
        bg = color16[attr.bg16];
    }

    // todo: color 256

    if (attr.flags & char_attribute::FG)
    {
        fg = attr.fg;
    }
    if (attr.flags & char_attribute::BG)
    {
        bg = attr.bg;
    }

    term_char->set_fg(fg);
    term_char->set_bg(bg);
}

freelibcxx::tuple<stand_term_char_t *, int, int> stand_terminal::previous_term_char(int row, int col)
{
    if (col == 0)
    {
        row--;
        col = viewport().right;
    }
    while (row >= 0)
    {
        if (history_[row].cols.size() == 0)
        {
            row--;
            col = viewport().right;
            continue;
        }
        if ((int)history_[row].cols.size() < col)
        {
            col = history_[row].cols.size();
        }
        return freelibcxx::make_tuple(get_char(row, col - 1), row, col - 1);
    }
    return freelibcxx::make_tuple(nullptr, row, col);
}

void flush_terminal(timeclock::microsecond_t) noexcept;

void schedule_flush_timer() noexcept
{
    {
        uctx::RawSpinLockUninterruptibleContext icu(flush_timer_lock);
        if (panic_mode || flush_timer_watcher != timer::invalid_watcher_id)
            return;
    }
    const auto watcher = timer::schedule_after(1000000 / 60, timer::timer_handler::bind<&flush_terminal>());
    if (watcher == timer::invalid_watcher_id)
        return;

    bool cancel_watcher = false;
    {
        uctx::RawSpinLockUninterruptibleContext icu(flush_timer_lock);
        if (panic_mode || flush_timer_watcher != timer::invalid_watcher_id)
            cancel_watcher = true;
        else
            flush_timer_watcher = watcher;
    }
    if (cancel_watcher)
        (void)timer::cancel(watcher);
}

void flush_terminal(timeclock::microsecond_t) noexcept
{
    bool stopped = false;
    {
        uctx::RawSpinLockUninterruptibleContext icu(flush_timer_lock);
        flush_timer_watcher = timer::invalid_watcher_id;
        stopped = panic_mode;
    }
    if (!stopped && !framebuffer_user_writer.load(std::memory_order_acquire))
        log::request_console_flush();
    // No reschedule: a new dirty write schedules the next coalesced window.
}

terminal_manager::terminal_manager(int nums, const fb::framebuffer_backend &backend)
    : terms_(memory::KernelAllocatorV)
    , backend_(backend)
{
    for (int i = 0; i < nums; i++)
    {
        terms_.push_back(1000);
    }
    switch_term(0);
}

bool terminal_manager::switch_term(int index)
{
    if (!valid_index(index))
    {
        return false;
    }

    if (index == user_terminal_index)
    {
        framebuffer_user_enabled_state.store(true, std::memory_order_release);
        timer::watcher_id watcher = timer::invalid_watcher_id;
        {
            uctx::RawSpinLockUninterruptibleContext icu(manager_lock_);
            pending_switch_ = -1;
            cur_ = index;
            watcher = framebuffer_handoff_watcher_;
            framebuffer_handoff_watcher_ = timer::invalid_watcher_id;
        }
        if (watcher != timer::invalid_watcher_id)
            (void)timer::cancel(watcher);
        // The frontend may have been offline while the kernel term was
        // active.  Re-enabling is idempotent and is intentionally sent even
        // when the writer is already present.
        dev::framebuffer::publish_ownership_event(true);
        return true;
    }

    framebuffer_user_enabled_state.store(false, std::memory_order_seq_cst);
    if (framebuffer_user_writer.load(std::memory_order_seq_cst))
    {
        bool notify = false;
        {
            uctx::RawSpinLockUninterruptibleContext icu(manager_lock_);
            if (pending_switch_ != index)
            {
                pending_switch_ = index;
                notify = true;
            }
        }
        if (notify)
        {
            dev::framebuffer::publish_ownership_event(false);
            const auto watcher = timer::schedule_after(
                250'000, timer::timer_handler::bind<&terminal_manager::force_framebuffer_handoff>(*this));
            bool keep_watcher = false;
            {
                uctx::RawSpinLockUninterruptibleContext icu(manager_lock_);
                if (pending_switch_ == index && framebuffer_handoff_watcher_ == timer::invalid_watcher_id)
                {
                    framebuffer_handoff_watcher_ = watcher;
                    keep_watcher = true;
                }
            }
            if (!keep_watcher)
                (void)timer::cancel(watcher);
        }
        return true;
    }

    timer::watcher_id watcher = timer::invalid_watcher_id;
    {
        uctx::RawSpinLockUninterruptibleContext icu(manager_lock_);
        pending_switch_ = -1;
        watcher = framebuffer_handoff_watcher_;
        framebuffer_handoff_watcher_ = timer::invalid_watcher_id;
        if (cur_ >= 0 && cur_ != index)
            terms_[cur_].detach_backend();
        cur_ = index;
    }
    if (watcher != timer::invalid_watcher_id)
        (void)timer::cancel(watcher);
    if (index == kernel_console_index)
    {
        reset_panic_term();
        log::request_console_flush();
    }
    return true;
}

void terminal_manager::framebuffer_writer_released()
{
    int pending = -1;
    timer::watcher_id watcher = timer::invalid_watcher_id;
    {
        uctx::RawSpinLockUninterruptibleContext icu(manager_lock_);
        pending = pending_switch_;
        watcher = framebuffer_handoff_watcher_;
        framebuffer_handoff_watcher_ = timer::invalid_watcher_id;
        if (pending == kernel_console_index)
        {
            pending_switch_ = -1;
            cur_ = kernel_console_index;
        }
    }
    if (watcher != timer::invalid_watcher_id)
        (void)timer::cancel(watcher);
    if (pending == kernel_console_index)
    {
        reset_panic_term();
        log::request_console_flush();
    }
}

void terminal_manager::force_framebuffer_handoff(timeclock::microsecond_t expiration) noexcept
{
    (void)expiration;
    bool pending = false;
    {
        uctx::RawSpinLockUninterruptibleContext icu(manager_lock_);
        pending = pending_switch_ == kernel_console_index && framebuffer_handoff_watcher_ != timer::invalid_watcher_id;
        framebuffer_handoff_watcher_ = timer::invalid_watcher_id;
    }
    (void)pending;
}

void terminal_manager::flush_active_terminal()
{
    int active = -1;
    {
        uctx::RawSpinLockUninterruptibleContext icu(manager_lock_);
        active = cur_;
    }
    if (valid_index(active))
        terms_[active].flush_dirty();
}

void terminal_manager::push_string(int index, freelibcxx::const_string_view str)
{
    bool wrote = false;
    {
        uctx::RawSpinLockUninterruptibleContext icu(manager_lock_);
        if (valid_index(index))
        {
            terms_[index].push_string(str);
            wrote = true;
        }
    }
    if (wrote)
        schedule_flush_timer();
}

void terminal_manager::commit_changes(int index)
{
    bool committed = false;
    {
        uctx::RawSpinLockUninterruptibleContext icu(manager_lock_);
        if (valid_index(index))
        {
            terms_[index].commit_changes();
            committed = true;
        }
    }
    if (committed)
        schedule_flush_timer();
}

int terminal_manager::term_index() const
{
    uctx::RawSpinLockUninterruptibleContext icu(manager_lock_);
    return cur_;
}

terminal_manager *get_terms() { return manager; }

fb::framebuffer_backend *get_framebuffer_backend()
{
    return early_terminal == nullptr ? nullptr : early_terminal->backend();
}

void set_framebuffer_user_writer(bool active)
{
    framebuffer_user_writer.store(active, std::memory_order_release);
    if (!active)
    {
        if (manager != nullptr)
            manager->framebuffer_writer_released();
        log::request_console_flush();
    }
}

bool try_acquire_framebuffer_user_writer()
{
    if (!framebuffer_user_enabled_state.load(std::memory_order_acquire))
        return false;
    bool expected = false;
    if (!framebuffer_user_writer.compare_exchange_strong(expected, true, std::memory_order_seq_cst))
        return false;
    if (framebuffer_kernel_rendering.load(std::memory_order_acquire))
    {
        framebuffer_render_wait.do_wait([] { return !framebuffer_kernel_rendering.load(std::memory_order_acquire); },
                                        nullptr, nullptr, nullptr, false, task::block_reason::mutex);
    }
    if (!framebuffer_user_enabled_state.load(std::memory_order_seq_cst))
    {
        set_framebuffer_user_writer(false);
        return false;
    }
    return true;
}

void release_framebuffer_user_writer() { set_framebuffer_user_writer(false); }

bool framebuffer_user_enabled() { return framebuffer_user_enabled_state.load(std::memory_order_acquire); }

NAOS_KASAN_NOSAN void early_init(kernel_start_args *args)
{
    if (args->fb_addr == 0 || args->fb_type != 1 || args->fb_bbp != 32 || args->fb_width == 0 || args->fb_height == 0 ||
        args->fb_pitch == 0)
    {
        early_terminal = nullptr;
        return;
    }

    fb::framebuffer_t fb{
        reinterpret_cast<void *>(args->fb_addr),
        phy_addr_t::from(args->fb_addr),
        args->fb_pitch,
        args->fb_width,
        args->fb_height,
        args->fb_bbp,
    };
    early_terminal = arch::device::vga::early_init(fb);
}
NAOS_KASAN_NOSAN void reset_early_paging()
{
    if (cmdline::get_bool("debug_early", false))
    {
        for (;;)
        {
        }
    }
    if (early_terminal == nullptr)
        return;

    auto fb = early_terminal->backend()->fb();

    u64 bytes = early_terminal->backend()->frame_bytes();
    u64 pages = (bytes + memory::page_size - 1) / memory::page_size;
    pages = memory::align_up(pages, arch::paging::big_pages);

    phy_addr_t pa = memory::va2pa(fb.ptr);

    void *virt =
        reinterpret_cast<void *>(memory::alloc_io_mmap_address(pages * memory::page_size, arch::paging::big_pages));

    /// print video card memory info
    KLOG_INFO("Vram address {} to {} pages {} bytes {} bbp {}", log::hex(pa()), log::hex(virt), pages, bytes, fb.bbp);

    memory::kernel_vm_info->paging().big_page_map_to(
        virt, pages, pa,
        arch::paging::flags::writable | arch::paging::flags::cache_disable | arch::paging::flags::write_through, 0);
    early_terminal->backend()->fb().ptr = virt;
}

void enter_panic_mode()
{
    timer::watcher_id watcher = timer::invalid_watcher_id;
    {
        uctx::RawSpinLockUninterruptibleContext icu(flush_timer_lock);
        panic_mode = true;
        watcher = flush_timer_watcher;
        flush_timer_watcher = timer::invalid_watcher_id;
    }
    if (watcher != timer::invalid_watcher_id)
        (void)timer::cancel(watcher);
}

void reset_panic_term()
{
    early_terminal->reattach_backend();
    early_terminal->mark_all_dirty();
    use_stand_terminal = false;
    framebuffer_user_enabled_state.store(false, std::memory_order_release);
    framebuffer_user_writer.store(false, std::memory_order_release);
}

void init()
{
    if (early_terminal == nullptr)
        return;

    if (!early_terminal->prepare_render_buffers())
        KLOG_WARN("unable to allocate early terminal row-render buffers; using per-cell framebuffer writes");

    manager = memory::KernelAllocatorV->New<terminal_manager>(terminal_manager::default_terminal_count,
                                                              *early_terminal->backend());
    // Runtime VT emulation belongs to consoled. Retain this manager only for
    // compatibility with early-console setup; it never owns runtime output.
    use_stand_terminal = false;
    framebuffer_user_enabled_state.store(true, std::memory_order_release);
    arch::device::vga::init();
}

void write_to(freelibcxx::const_string_view sv, int index)
{
    if (use_stand_terminal)
    {
        manager->push_string(index, sv);
    }
    else
    {
        if (early_terminal != nullptr)
        {
            early_terminal->push_string(sv);
            schedule_flush_timer();
        }
    }
}

void write_to_klog(freelibcxx::const_string_view sv) { write_to(sv, 0); }

void flush_pending()
{
    bool stopped = false;
    {
        uctx::RawSpinLockUninterruptibleContext icu(flush_timer_lock);
        stopped = panic_mode;
    }
    if (stopped || framebuffer_user_writer.load(std::memory_order_acquire))
        return;

    if (use_stand_terminal)
    {
        if (manager != nullptr)
            manager->flush_active_terminal();
    }
    else if (early_terminal != nullptr)
    {
        early_terminal->flush_dirty();
    }
}

void commit_changes(int index)
{
    if (use_stand_terminal)
    {
        manager->commit_changes(index);
    }
}

void flush_active_terminal()
{
    if (use_stand_terminal && manager != nullptr)
        manager->flush_active_terminal();
}

} // namespace term
