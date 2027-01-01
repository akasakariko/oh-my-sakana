#include <stddef.h>
#include <stdint.h>

struct report;
struct finding { size_t start, end; const char *message; size_t message_len; };
struct report *oms_prism_parse(const uint8_t *text, size_t length);
int oms_prism_next(struct report *report, struct finding *out);
void oms_prism_free(struct report *report);
