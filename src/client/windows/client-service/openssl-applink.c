/*
 * OpenSSL DLL builds require applink.c in the executable that passes
 * CRT FILE pointers into libcrypto (certificate and key loading).
 */
#include <openssl/applink.c>
