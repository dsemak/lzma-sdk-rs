/* build.rs compiles this file on its own. It does not use the SDK. */

#if defined(_WIN32) || defined(__CYGWIN__)
  #include <windows.h>
#elif defined(__APPLE__) || defined(__FreeBSD__) || defined(__DragonFly__) \
    || defined(__NetBSD__) || defined(__OpenBSD__)
  #define USE_SYSCTL
  #include <stddef.h>
  #include <sys/types.h>
  #include <sys/sysctl.h>
#elif defined(__unix__) || defined(__unix) || defined(_AIX) || defined(__HAIKU__)
  #include <unistd.h>
#endif

unsigned long long LzmaSdkRs_GetPhysicalMemory(void)
{
#if defined(_WIN32) || defined(__CYGWIN__)

  MEMORYSTATUSEX status;
  status.dwLength = (DWORD)sizeof(status);
  if (GlobalMemoryStatusEx(&status))
    return status.ullTotalPhys;

#elif defined(USE_SYSCTL)

  /* The older name can give 32 bits, also on 64-bit systems. */
  #if defined(HW_MEMSIZE)
  int name[2] = { CTL_HW, HW_MEMSIZE };
  #elif defined(HW_PHYSMEM64)
  int name[2] = { CTL_HW, HW_PHYSMEM64 };
  #else
  int name[2] = { CTL_HW, HW_PHYSMEM };
  #endif
  union
  {
    unsigned int u32;
    unsigned long long u64;
  } value;
  size_t size = sizeof(value.u64);
  if (sysctl(name, 2, &value, &size, NULL, 0) == 0)
  {
    if (size == sizeof(value.u64))
      return value.u64;
    if (size == sizeof(value.u32))
      return value.u32;
  }

#elif defined(_SC_PHYS_PAGES) && defined(_SC_PAGESIZE)

  const long pages = sysconf(_SC_PHYS_PAGES);
  const long page_size = sysconf(_SC_PAGESIZE);
  if (pages > 0 && page_size > 0)
    return (unsigned long long)pages * (unsigned long long)page_size;

#endif

  return 0;
}
