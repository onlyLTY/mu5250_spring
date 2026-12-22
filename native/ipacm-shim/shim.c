/* M1 仅用于验证共享库的交叉编译，保留原厂 ipacm 行为。 */
int mu5250_ipacm_shim_version(void) {
    return 1;
}
