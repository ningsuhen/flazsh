/* Stand-in for libcap's <sys/capability.h>. Ubuntu's zsh-dev config.h sets
   HAVE_SYS_CAPABILITY_H, so zsh_system.h includes it, but the module never calls libcap. */
#ifndef FLAZSH_SHIM_SYS_CAPABILITY_H
#define FLAZSH_SHIM_SYS_CAPABILITY_H
typedef void *cap_t;
#endif
