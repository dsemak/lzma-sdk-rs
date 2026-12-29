
/* build.rs appends this file to a copy of LzmaEnc.c, because it calls static functions. It also adds
   the fields flushFinder and flushAhead to CLzmaEnc.

   The SDK compares fewer bytes than usual at the last positions before the end of the input. A
   position that is added to a search tree in this way is in the wrong place once more input follows,
   and later searches return matches that are not there. So during a flush the encoder uses the match
   finder through the functions below. The match finder stops at the first of these positions, and
   flushAhead is the number of bytes that the encoder is ahead of it. The match finder adds the
   positions when there is more input. */

#include "7zVersion.h"

void LzFindFlush_Resume(CMatchFinder *p);

/* Returns the number of positions that can be added to the match finder now. */
static UInt32 LzmaEncFlush_GetNumReady(const CMatchFinder *mf)
{
  const UInt32 avail = Inline_MatchFinder_GetNumAvailableBytes(mf);
  /* Since SDK 23.01 the match finder cannot go on if its position wraps around zero while fewer than
     numHashBytes bytes are left. With one more byte it never stops there. */
  UInt32 needed = mf->numHashBytes + 1;
  if (mf->btMode && needed < mf->matchMaxLen)
    needed = mf->matchMaxLen;
  return avail < needed ? 0 : avail - needed + 1;
}

static void LzmaEncFlush_CatchUp(CLzmaEnc *p)
{
  UInt32 num = LzmaEncFlush_GetNumReady(&p->matchFinderBase);
  if (num > p->flushAhead)
    num = p->flushAhead;
  if (num != 0)
  {
    p->flushFinder.Skip(&p->matchFinderBase, num);
    p->flushAhead -= num;
  }
}

static void LzmaEncFlush_Init(void *pp)
{
  CLzmaEnc *p = (CLzmaEnc *)pp;
  p->flushFinder.Init(&p->matchFinderBase);
}

static UInt32 LzmaEncFlush_GetNumAvailableBytes(void *pp)
{
  const CLzmaEnc *p = (const CLzmaEnc *)pp;
  return Inline_MatchFinder_GetNumAvailableBytes(&p->matchFinderBase) - p->flushAhead;
}

static const Byte *LzmaEncFlush_GetPointerToCurrentPos(void *pp)
{
  const CLzmaEnc *p = (const CLzmaEnc *)pp;
  return Inline_MatchFinder_GetPointerToCurrentPos(&p->matchFinderBase) + p->flushAhead;
}

#if MY_VER_MAJOR < 16
static Byte LzmaEncFlush_GetIndexByte(void *pp, Int32 index)
{
  return LzmaEncFlush_GetPointerToCurrentPos(pp)[index];
}
#endif

#if MY_VER_MAJOR < 23
#define FLUSH_MATCHES UInt32
#define FLUSH_NO_MATCHES(distances) 0
#else
#define FLUSH_MATCHES UInt32 *
#define FLUSH_NO_MATCHES(distances) (distances)
#endif

static FLUSH_MATCHES LzmaEncFlush_GetMatches(void *pp, UInt32 *distances)
{
  CLzmaEnc *p = (CLzmaEnc *)pp;
  if (p->flushAhead == 0 && LzmaEncFlush_GetNumReady(&p->matchFinderBase) != 0)
    return p->flushFinder.GetMatches(&p->matchFinderBase, distances);
  p->flushAhead++;
  return FLUSH_NO_MATCHES(distances);
}

static void LzmaEncFlush_Skip(void *pp, UInt32 num)
{
  CLzmaEnc *p = (CLzmaEnc *)pp;
  p->flushAhead += num;
  LzmaEncFlush_CatchUp(p);
}

void LzmaEncFlush_Begin(CLzmaEncHandle pp)
{
  CLzmaEnc *p = (CLzmaEnc *)pp;
  p->flushFinder = p->matchFinder;
  p->flushAhead = 0;
  p->matchFinder.Init = LzmaEncFlush_Init;
  #if MY_VER_MAJOR < 16
  p->matchFinder.GetIndexByte = LzmaEncFlush_GetIndexByte;
  #endif
  p->matchFinder.GetNumAvailableBytes = LzmaEncFlush_GetNumAvailableBytes;
  p->matchFinder.GetPointerToCurrentPos = LzmaEncFlush_GetPointerToCurrentPos;
  p->matchFinder.GetMatches = LzmaEncFlush_GetMatches;
  p->matchFinder.Skip = LzmaEncFlush_Skip;
  p->matchFinderObj = p;
}

void LzmaEncFlush_Resume(CLzmaEncHandle pp, int flushing)
{
  CLzmaEnc *p = (CLzmaEnc *)pp;
  LzFindFlush_Resume(&p->matchFinderBase);
  if (flushing)
  {
    LzmaEncFlush_CatchUp(p);
    return;
  }
  if (p->flushAhead != 0)
    p->flushFinder.Skip(&p->matchFinderBase, p->flushAhead);
  p->flushAhead = 0;
  p->matchFinder = p->flushFinder;
  p->matchFinderObj = &p->matchFinderBase;
}

SRes LzmaEncFlush_SetLcLpPb(CLzmaEncHandle pp, unsigned lc, unsigned lp, unsigned pb, ISzAlloc *alloc)
{
  CLzmaEnc *p = (CLzmaEnc *)pp;
  const unsigned lclp = lc + lp;
  if (p->lclp != lclp)
  {
    const size_t size = ((size_t)0x300 << lclp) * sizeof(CLzmaProb);
    CLzmaProb *probs = (CLzmaProb *)alloc->Alloc(alloc, size);
    CLzmaProb *savedProbs = (CLzmaProb *)alloc->Alloc(alloc, size);
    if (!probs || !savedProbs)
    {
      alloc->Free(alloc, probs);
      alloc->Free(alloc, savedProbs);
      return SZ_ERROR_MEM;
    }
    LzmaEnc_FreeLits(p, alloc);
    p->litProbs = probs;
    p->saveState.litProbs = savedProbs;
    p->lclp = lclp;
  }
  p->lc = lc;
  p->lp = lp;
  p->pb = pb;
  LzmaEnc_Init(p);
  return SZ_OK;
}
