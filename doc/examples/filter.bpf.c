#include "bpf_event.h"

// Keep CPU 2 hits and report an application-defined 64-bit value.
__UINT64_TYPE__ filter(const struct naos_bpf_event_v1 *event)
{
    return event->cpu == 2 ? event->tid + event->sequence : 0;
}
