#ifndef OMS_DARWIN_SEALED_BOOTSTRAP_H
#define OMS_DARWIN_SEALED_BOOTSTRAP_H
#include <stddef.h>

/* All arguments are constructed by OMS's typed, trusted install manifest.
 * No source text, project config, arbitrary command, or peer-provided path. */
struct oms_clang_assets {
    int cpp;
    const char *dso;
    const char *sdk;
    const char *resource_include;
    const char *sdk_include;
    const char *cpp_include[2];
    size_t cpp_count;
};
/* Open the exact compiler and resolve only the fixed CIndex ABI, after seal. */
int oms_clang_prepare(const struct oms_clang_assets *assets);
/* Called only after exact READY and closing the temporary controller FD. */
int oms_clang_lsp(void);

#endif
