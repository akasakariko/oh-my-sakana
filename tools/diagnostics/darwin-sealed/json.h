#ifndef OMS_SEALED_JSON_H
#define OMS_SEALED_JSON_H
#include <stddef.h>
#include <stdint.h>
#define OMS_JSON_TOKENS 4096
enum jkind { J_BAD, J_OBJ, J_ARR, J_STR, J_NUM, J_ATOM };
struct jt { enum jkind kind; size_t lo, hi; int next; };
struct json { const char *s; size_t n, at; int count; struct jt t[OMS_JSON_TOKENS]; };
int json_parse(struct json *, const char *, size_t);
int json_get(const struct json *,int,const char *);
int json_first(const struct json *,int);
int json_equal(const struct json *,int,const char *);
char *json_string(const struct json *,int,size_t);
int json_integer(const struct json *,int,int64_t *);
int json_utf8_valid(const char *,size_t);
struct out { char *data; size_t n, cap; int failed; };
int out_init(struct out *,size_t);
void out_put(struct out *,const char *);
void out_number(struct out *,int64_t);
void out_string(struct out *,const char *);
void out_free(struct out *);
int frame_read(char **,size_t *);
int frame_write(const struct out *);
#endif
