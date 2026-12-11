#define _GNU_SOURCE
#include <dlfcn.h>
#include <lmdb.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static int (*cursor_get)(MDB_cursor *, MDB_val *, MDB_val *, MDB_cursor_op);
static int (*dbi_open)(MDB_txn *, const char *, unsigned, MDB_dbi *);
static pthread_once_t resolve = PTHREAD_ONCE_INIT;
static _Atomic MDB_dbi kind_index;

static void load_lmdb(void) {
  cursor_get = dlsym(RTLD_NEXT, "mdb_cursor_get");
  dbi_open = dlsym(RTLD_NEXT, "mdb_dbi_open");
  if (!cursor_get || !dbi_open) abort();
}

int mdb_dbi_open(MDB_txn *txn, const char *name, unsigned flags, MDB_dbi *dbi) {
  pthread_once(&resolve, load_lmdb);
  int result = dbi_open(txn, name, flags, dbi);
  if (!result && name && strcmp(name, "rasgueadb_defaultDb__Event__kind") == 0) {
    atomic_store(&kind_index, *dbi);
  }
  return result;
}

int mdb_cursor_get(MDB_cursor *cursor, MDB_val *key, MDB_val *value, MDB_cursor_op op) {
  pthread_once(&resolve, load_lmdb);
  int result = cursor_get(cursor, key, value, op);
  if (result || !key || key->mv_size < sizeof(uint64_t) ||
    mdb_cursor_dbi(cursor) != atomic_load(&kind_index)) return result;
  uint64_t kind;
  memcpy(&kind, key->mv_data, sizeof kind);
  if (kind != 1 || unlink("/fixture/armed") != 0) return result;

  // Hold the very transaction used by the NEG query, after a real cursor row.
  FILE *marker = fopen("/fixture/.reader", "w");
  if (!marker || fprintf(marker, "%zu\n", mdb_txn_id(mdb_cursor_txn(cursor))) < 0 ||
    fclose(marker) || rename("/fixture/.reader", "/fixture/reader")) abort();
  for (int i = 0; i < 90000; ++i) {
    if (access("/fixture/release", F_OK) == 0) return result;
    usleep(1000);
  }
  abort();
}
