
/* build.rs puts this file after the includes of a copy of LzFind.c, where the code for binary trees
uses it. */

#if defined(_MSC_VER) && !defined(__clang__) && (defined(_M_X64) || defined(_M_ARM64))
#include <intrin.h>
#define MATCH_WORDS
#elif (defined(__GNUC__) || defined(__clang__)) && (defined(__x86_64__) || defined(__aarch64__)) \
    && defined(__BYTE_ORDER__) && __BYTE_ORDER__ == __ORDER_LITTLE_ENDIAN__
#define MATCH_WORDS
#endif

#ifdef MATCH_WORDS

/* Returns how many low bytes of x are zero. x must not be 0. */
static __inline unsigned CountZeroBytes(UInt64 x)
{
  #if defined(_MSC_VER) && !defined(__clang__)
  unsigned long index;
  _BitScanForward64(&index, x);
  return (unsigned)index >> 3;
  #else
  return (unsigned)__builtin_ctzll(x) >> 3;
  #endif
}

/* Returns the bytes at a and b that differ as nonzero bytes. */
static __inline UInt64 DiffWords(const Byte *a, const Byte *b)
{
  UInt64 x, y;
  memcpy(&x, a, sizeof(x));
  memcpy(&y, b, sizeof(y));
  return x ^ y;
}

#endif

/* Returns the length of the match of pb and cur, of which len bytes are already known to be equal.
It is at most lenLimit, and len must not be more than that. Nothing after lenLimit is read, because the
input can end there. */
static __inline unsigned GetMatchLen(const Byte *pb, const Byte *cur, unsigned len, unsigned lenLimit)
{
  #ifdef MATCH_WORDS
  while (lenLimit - len >= 8)
  {
    const UInt64 diff = DiffWords(pb + len, cur + len);
    if (diff != 0)
      return len + CountZeroBytes(diff);
    len += 8;
  }
  if (len != lenLimit && lenLimit >= 8)
  {
    /* The last 8 bytes before the limit, without those before len. */
    const unsigned start = lenLimit - 8;
    const UInt64 diff = DiffWords(pb + start, cur + start) >> ((len - start) * 8);
    return diff != 0 ? len + CountZeroBytes(diff) : lenLimit;
  }
  #endif
  while (len != lenLimit && pb[len] == cur[len])
    len++;
  return len;
}

/* Loads the hash table entries for a later position into the cache. The tables are often larger than
the cache. This must use the same hashes as HASH4_CALC, or it only costs time. */
#if defined(__GNUC__) || defined(__clang__)
#define PREFETCH_DISTANCE 4
#define PREFETCH_HASH4 \
  if (lenLimit >= PREFETCH_DISTANCE + 4) \
  { \
    const Byte *next = cur + PREFETCH_DISTANCE; \
    const UInt32 h = p->crc[next[0]] ^ next[1] ^ ((UInt32)next[2] << 8); \
    __builtin_prefetch(p->hash + kFix3HashSize + (h & (kHash3Size - 1))); \
    __builtin_prefetch(p->hash + kFix4HashSize + ((h ^ (p->crc[next[3]] << 5)) & p->hashMask)); \
  }
#else
#define PREFETCH_HASH4
#endif
