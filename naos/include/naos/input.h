#pragma once

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Uniform 24-byte evdev-compatible input event shared across kernel PS/2,
 * VirtIO-Input, inputd, batched channels, and MemoryObject SPSC rings. */
typedef struct na_input_event
{
    uint64_t timestamp_ns; /* CLOCK_MONOTONIC nanoseconds */
    uint32_t device_id;    /* 0 from raw drivers; assigned by inputd */
    uint16_t type;         /* Linux evdev EV_* */
    uint16_t code;         /* Linux evdev KEY / BTN / REL / ABS / SYN / LED code */
    int32_t value;         /* 0=up,1=down,2=repeat; rel delta; abs coord */
    uint32_t flags;        /* NA_INPUT_EVENT_FLAG_* */
} na_input_event_t;

#define NA_INPUT_EVENT_FLAG_SYNTHETIC ((uint32_t)1u << 0)

/* Transport modes */
#define NA_INPUT_TRANSPORT_BATCHED_CHANNEL ((uint32_t)1u)
#define NA_INPUT_TRANSPORT_MEMORY_RING ((uint32_t)2u)

/* Bus types */
#define NA_INPUT_BUS_PS2 ((uint32_t)1u)
#define NA_INPUT_BUS_VIRTIO ((uint32_t)2u)
#define NA_INPUT_BUS_USB ((uint32_t)3u)
#define NA_INPUT_BUS_VIRTUAL ((uint32_t)4u)

/* Session roles */
#define NA_INPUT_ROLE_CONSOLE_VT ((uint32_t)1u)
#define NA_INPUT_ROLE_COMPOSITOR ((uint32_t)2u)
#define NA_INPUT_ROLE_MONITOR ((uint32_t)3u)

/* Framebuffer ownership event kinds */
#define NA_FB_OWNERSHIP_KERNEL_PREEMPT ((uint32_t)1u)
#define NA_FB_OWNERSHIP_KERNEL_RESTORE ((uint32_t)2u)

/* Batched channel wire frame header (8 bytes) followed by count * na_input_event_t
 * when kind == NA_INPUT_FRAME_EVENT_BATCH, or na_input_control_frame_t when
 * kind == NA_INPUT_FRAME_CONTROL. */
#define NA_INPUT_BATCH_MAGIC ((uint32_t)0x4E494231u) /* 'NIB1' */
#define NA_INPUT_FRAME_EVENT_BATCH ((uint16_t)0u)
#define NA_INPUT_FRAME_CONTROL ((uint16_t)1u)
#define NA_INPUT_BATCH_MAX_EVENTS ((uint16_t)64u)

typedef struct na_input_batch_header
{
    uint32_t magic;
    uint16_t kind;
    uint16_t count;
} na_input_batch_header_t;

/* Control event kinds carried on the control/stream channel */
#define NA_INPUT_CTRL_WAKE ((uint32_t)0u)
#define NA_INPUT_CTRL_DEVICE_ADDED ((uint32_t)1u)
#define NA_INPUT_CTRL_DEVICE_REMOVED ((uint32_t)2u)
#define NA_INPUT_CTRL_FOCUS_ENTER ((uint32_t)3u)
#define NA_INPUT_CTRL_FOCUS_LEAVE ((uint32_t)4u)
#define NA_INPUT_CTRL_DISPLAY_SUSPEND ((uint32_t)5u)
#define NA_INPUT_CTRL_DISPLAY_RESUME ((uint32_t)6u)

#define NA_INPUT_CTRL_MAX_PRESSED_KEYS 16u

typedef struct na_input_control_frame
{
    uint32_t control_kind;
    uint32_t device_id;
    uint32_t led_mask;
    uint32_t pressed_count;
    uint64_t token; /* seat_generation or switch_token */
    uint16_t pressed_keys[NA_INPUT_CTRL_MAX_PRESSED_KEYS];
} na_input_control_frame_t;

/* Shared-memory SPSC Ring header (128 bytes, two 64-byte cachelines).
 * Immediately followed by na_input_event_t slots[capacity]. */
#define NA_INPUT_RING_MAGIC ((uint32_t)0x4E495231u) /* 'NIR1' */
#define NA_INPUT_RING_VERSION ((uint16_t)1u)
#define NA_INPUT_RING_HEADER_BYTES ((uint32_t)128u)

typedef struct na_input_ring_header
{
    /* Cacheline 0: static metadata + producer-written atomics */
    uint32_t magic;
    uint16_t version;
    uint16_t entry_size;
    uint32_t capacity;
    uint32_t mask;
    uint64_t write_seq;
    uint64_t dropped_events;
    uint8_t pad0[32];

    /* Cacheline 1: consumer-written atomics */
    uint64_t read_seq;
    uint32_t notify_armed;
    uint32_t pad1;
    uint8_t pad2[48];
} na_input_ring_header_t;

/* Standard Linux evdev event types */
#define NA_EV_SYN ((uint16_t)0x00u)
#define NA_EV_KEY ((uint16_t)0x01u)
#define NA_EV_REL ((uint16_t)0x02u)
#define NA_EV_ABS ((uint16_t)0x03u)
#define NA_EV_LED ((uint16_t)0x11u)

/* Synchronization codes */
#define NA_SYN_REPORT ((uint16_t)0u)
#define NA_SYN_DROPPED ((uint16_t)3u)

/* Relative axes */
#define NA_REL_X ((uint16_t)0x00u)
#define NA_REL_Y ((uint16_t)0x01u)
#define NA_REL_HWHEEL ((uint16_t)0x06u)
#define NA_REL_WHEEL ((uint16_t)0x08u)

/* Absolute axes */
#define NA_ABS_X ((uint16_t)0x00u)
#define NA_ABS_Y ((uint16_t)0x01u)
#define NA_ABS_PRESSURE ((uint16_t)0x18u)

/* LEDs */
#define NA_LED_NUML ((uint16_t)0x00u)
#define NA_LED_CAPSL ((uint16_t)0x01u)
#define NA_LED_SCROLLL ((uint16_t)0x02u)

#define NA_LED_BIT_NUML ((uint32_t)1u << 0)
#define NA_LED_BIT_CAPSL ((uint32_t)1u << 1)
#define NA_LED_BIT_SCROLLL ((uint32_t)1u << 2)

/* Key values */
#define NA_KEY_VALUE_RELEASE ((int32_t)0)
#define NA_KEY_VALUE_PRESS ((int32_t)1)
#define NA_KEY_VALUE_REPEAT ((int32_t)2)

/* Linux evdev standard key codes */
#define NA_KEY_RESERVED 0u
#define NA_KEY_ESC 1u
#define NA_KEY_1 2u
#define NA_KEY_2 3u
#define NA_KEY_3 4u
#define NA_KEY_4 5u
#define NA_KEY_5 6u
#define NA_KEY_6 7u
#define NA_KEY_7 8u
#define NA_KEY_8 9u
#define NA_KEY_9 10u
#define NA_KEY_0 11u
#define NA_KEY_MINUS 12u
#define NA_KEY_EQUAL 13u
#define NA_KEY_BACKSPACE 14u
#define NA_KEY_TAB 15u
#define NA_KEY_Q 16u
#define NA_KEY_W 17u
#define NA_KEY_E 18u
#define NA_KEY_R 19u
#define NA_KEY_T 20u
#define NA_KEY_Y 21u
#define NA_KEY_U 22u
#define NA_KEY_I 23u
#define NA_KEY_O 24u
#define NA_KEY_P 25u
#define NA_KEY_LEFTBRACE 26u
#define NA_KEY_RIGHTBRACE 27u
#define NA_KEY_ENTER 28u
#define NA_KEY_LEFTCTRL 29u
#define NA_KEY_A 30u
#define NA_KEY_S 31u
#define NA_KEY_D 32u
#define NA_KEY_F 33u
#define NA_KEY_G 34u
#define NA_KEY_H 35u
#define NA_KEY_J 36u
#define NA_KEY_K 37u
#define NA_KEY_L 38u
#define NA_KEY_SEMICOLON 39u
#define NA_KEY_APOSTROPHE 40u
#define NA_KEY_GRAVE 41u
#define NA_KEY_LEFTSHIFT 42u
#define NA_KEY_BACKSLASH 43u
#define NA_KEY_Z 44u
#define NA_KEY_X 45u
#define NA_KEY_C 46u
#define NA_KEY_V 47u
#define NA_KEY_B 48u
#define NA_KEY_N 49u
#define NA_KEY_M 50u
#define NA_KEY_COMMA 51u
#define NA_KEY_DOT 52u
#define NA_KEY_SLASH 53u
#define NA_KEY_RIGHTSHIFT 54u
#define NA_KEY_KPASTERISK 55u
#define NA_KEY_LEFTALT 56u
#define NA_KEY_SPACE 57u
#define NA_KEY_CAPSLOCK 58u
#define NA_KEY_F1 59u
#define NA_KEY_F2 60u
#define NA_KEY_F3 61u
#define NA_KEY_F4 62u
#define NA_KEY_F5 63u
#define NA_KEY_F6 64u
#define NA_KEY_F7 65u
#define NA_KEY_F8 66u
#define NA_KEY_F9 67u
#define NA_KEY_F10 68u
#define NA_KEY_NUMLOCK 69u
#define NA_KEY_SCROLLLOCK 70u
#define NA_KEY_KP7 71u
#define NA_KEY_KP8 72u
#define NA_KEY_KP9 73u
#define NA_KEY_KPMINUS 74u
#define NA_KEY_KP4 75u
#define NA_KEY_KP5 76u
#define NA_KEY_KP6 77u
#define NA_KEY_KPPLUS 78u
#define NA_KEY_KP1 79u
#define NA_KEY_KP2 80u
#define NA_KEY_KP3 81u
#define NA_KEY_KP0 82u
#define NA_KEY_KPDOT 83u
#define NA_KEY_F11 87u
#define NA_KEY_F12 88u
#define NA_KEY_KPENTER 96u
#define NA_KEY_RIGHTCTRL 97u
#define NA_KEY_KPSLASH 98u
#define NA_KEY_SYSRQ 99u
#define NA_KEY_RIGHTALT 100u
#define NA_KEY_HOME 102u
#define NA_KEY_UP 103u
#define NA_KEY_PAGEUP 104u
#define NA_KEY_LEFT 105u
#define NA_KEY_RIGHT 106u
#define NA_KEY_END 107u
#define NA_KEY_DOWN 108u
#define NA_KEY_PAGEDOWN 109u
#define NA_KEY_INSERT 110u
#define NA_KEY_DELETE 111u
#define NA_KEY_MUTE 113u
#define NA_KEY_VOLUMEDOWN 114u
#define NA_KEY_VOLUMEUP 115u
#define NA_KEY_POWER 116u
#define NA_KEY_PAUSE 119u
#define NA_KEY_LEFTMETA 125u
#define NA_KEY_RIGHTMETA 126u
#define NA_KEY_COMPOSE 127u
#define NA_KEY_CALC 140u
#define NA_KEY_PLAYPAUSE 164u
#define NA_KEY_STOPCD 166u

/* Mouse buttons (Linux evdev BTN_MOUSE) */
#define NA_BTN_LEFT 0x110u
#define NA_BTN_RIGHT 0x111u
#define NA_BTN_MIDDLE 0x112u
#define NA_BTN_SIDE 0x113u
#define NA_BTN_EXTRA 0x114u

#ifdef __cplusplus
static_assert(sizeof(na_input_event_t) == 24, "na_input_event_t must be 24 bytes");
static_assert(sizeof(na_input_batch_header_t) == 8, "na_input_batch_header_t must be 8 bytes");
static_assert(sizeof(na_input_ring_header_t) == 128, "na_input_ring_header_t must be 128 bytes");
}
#endif
