#include "bpf_event.h"

// Keep every observed entry. The final report separates events lost in
// the kernel from results discarded under channel backpressure.
__UINT64_TYPE__ filter(const struct naos_bpf_event_v1 *event) { return event->sequence; }
