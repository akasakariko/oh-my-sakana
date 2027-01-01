#ifndef OMS_SWIFT_DIAGNOSTICS_H
#define OMS_SWIFT_DIAGNOSTICS_H
#include <stddef.h>
#include <stdint.h>
typedef struct oms_sk_report oms_sk_report;
struct oms_sk_finding { int severity; int64_t line, column, start, length; const char *message; size_t size; };
int oms_sk_start(void);
void oms_sk_stop(void);
oms_sk_report *oms_sk_analyze(const char *text, size_t size, uint64_t revision);
int oms_sk_partial(const oms_sk_report *r);
long oms_sk_count(const oms_sk_report *r);
int oms_sk_entry(const oms_sk_report *r, size_t at, struct oms_sk_finding *out);
void oms_sk_free(oms_sk_report *r);
#endif
