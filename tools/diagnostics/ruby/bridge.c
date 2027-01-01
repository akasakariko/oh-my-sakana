/* Pinned Prism, directly over the immutable buffer; no MRI, gem loader or
 * project filesystem APIs. Go owns the parser's input copy until free. */
#include "bridge.h"
#include "prism.h"

struct report {
    pm_parser_t parser;
    pm_node_t *root;
    pm_list_node_t *next;
    const uint8_t *text;
    size_t length;
};

void oms_prism_free(struct report *r) {
    if (!r) return;
    if (r->root) pm_node_destroy(&r->parser, r->root);
    pm_parser_free(&r->parser);
    free(r);
}

struct report *oms_prism_parse(const uint8_t *text, size_t length) {
    if (!text || length > 256u * 1024u) return NULL;
    struct report *r = calloc(1, sizeof(*r));
    if (!r) return NULL;
    r->text = text;
    r->length = length;
    pm_parser_init(&r->parser, text, length, NULL);
    r->root = pm_parse(&r->parser);
    /* The LSP buffer already holds UTF-8. Do not report ranges derived
     * from a conflicting encoding pragma, or silently clip an error set. */
    if (!r->root || !r->parser.encoding ||
        (strcmp(r->parser.encoding->name, "UTF-8") &&
         strcmp(r->parser.encoding->name, "US-ASCII")) ||
        r->parser.error_list.size > 256) {
        oms_prism_free(r);
        return NULL;
    }
    r->next = r->parser.error_list.head;
    return r;
}

int oms_prism_next(struct report *r, struct finding *out) {
    if (!r->next) return 0;
    /* pm_diagnostic_t embeds pm_list_node_t as its first field. */
    const pm_diagnostic_t *d = (const pm_diagnostic_t *)r->next;
    r->next = r->next->next;
    uintptr_t start = (uintptr_t)d->location.start, end = (uintptr_t)d->location.end;
    uintptr_t src = (uintptr_t)r->text;
    if (d->diag_id == PM_ERR_NESTING_TOO_DEEP) return -1;
    if (start < src || end < start || end - src > r->length || !d->message) return -1;
    size_t n = 0;
    while (n <= 4096 && d->message[n]) ++n;
    if (!n || n > 4096) return -1;
    *out = (struct finding){start - src, end - src, d->message, n};
    return 1;
}
