
/* build.rs appends this file to a copy of LzmaEnc.c. It also adds the fields isStopped, stopData and
   stopped to CLzmaEnc, and the code that uses them. */

void LzmaEncStop_Set(CLzmaEncHandle pp, int (*isStopped)(const void *data), const void *data)
{
  CLzmaEnc *p = (CLzmaEnc *)pp;
  p->isStopped = isStopped;
  p->stopData = data;
}
