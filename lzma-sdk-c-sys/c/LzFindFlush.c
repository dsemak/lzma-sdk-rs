
/* build.rs appends this file to a copy of LzFind.c, because it calls static functions. */

/* Lets the match finder read again after it has seen the end of the input. */
void LzFindFlush_Resume(CMatchFinder *p)
{
  p->streamEndWasReached = 0;
  if (MatchFinder_NeedMove(p))
    MatchFinder_MoveBlock(p);
  MatchFinder_ReadBlock(p);
  MatchFinder_SetLimits(p);
}
