
/* build.rs appends this file to a copy of LzmaEnc.c, because it calls static functions. */

#include "7zVersion.h"

SRes LzmaEncStep_Prepare(CLzmaEncHandle pp, ISeqOutStream *outStream, ISeqInStream *inStream,
    ISzAlloc *alloc, ISzAlloc *allocBig)
{
  return LzmaEnc_Prepare(pp, outStream, inStream, alloc, allocBig);
}

SRes LzmaEncStep_Code(CLzmaEncHandle pp, int *finished, UInt64 *processed)
{
  CLzmaEnc *p = (CLzmaEnc *)pp;
  #if MY_VER_MAJOR < 19
  SRes res = LzmaEnc_CodeOneBlock(p, False, 0, 0);
  #else
  SRes res = LzmaEnc_CodeOneBlock(p, 0, 0);
  #endif
  *finished = (p->finished != 0);
  *processed = p->nowPos64;
  return res;
}
