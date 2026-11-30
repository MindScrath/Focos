    .section .text
    .balign 4
    .globl focos_enter_user
focos_enter_user:
    # 保存一次正常 Rust 调用所需的内核状态，用户态永远不能访问这个栈。
    addi sp, sp, -256
    sd ra, 0(sp)
    sd gp, 8(sp)
    sd tp, 16(sp)
    .irp n,0,1,2,3,4,5,6,7,8,9,10,11
        sd s\n, 24+8*\n(sp)
    .endr
    csrr t0, satp
    sd t0, 120(sp)
    csrr t0, sstatus
    sd t0, 128(sp)
    li t1, 0x6000
    and t0, t0, t1
    beqz t0, 1f
    frcsr t0
    sd t0, 136(sp)
    .irp n,0,1,2,3,4,5,6,7,8,9,10,11
        fsd fs\n, 144+8*\n(sp)
    .endr
1:
    mv t6, a0
    sd sp, {kernel_sp}(t6)
    csrw satp, a1
    sfence.vma
    # 清除 SPP/SIE/SUM/MXR。sret 进入 U，SPIE 允许随后处理真实时钟。
    li t0, 0xc0102
    csrc sstatus, t0
    li t0, 0x6020
    csrs sstatus, t0
    ld t0, {pc}(t6)
    csrw sepc, t0
    ld t0, {fcsr}(t6)
    fscsr t0
    .irp n,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31
        fld f\n, {fp}+8*\n(t6)
    .endr
    csrw sscratch, t6
    .irp n,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30
        ld x\n, 8*\n(t6)
    .endr
    ld t6, 248(t6)
    sret

    .balign 4
    .globl focos_trap_entry
focos_trap_entry:
    # sscratch 在 U 模式保存内核上下文指针，在 S 模式为零。
    csrrw t6, sscratch, t6
    beqz t6, .Lsupervisor
    .irp n,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30
        sd x\n, 8*\n(t6)
    .endr
    csrrw t0, sscratch, zero
    sd t0, 248(t6)
    csrr t0, sepc
    sd t0, {pc}(t6)
    frcsr t0
    sd t0, {fcsr}(t6)
    .irp n,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31
        fsd f\n, {fp}+8*\n(t6)
    .endr
    ld sp, {kernel_sp}(t6)
    ld t0, 120(sp)
    csrw satp, t0
    sfence.vma
    ld t0, 128(sp)
    li t1, 0x6000
    and t1, t0, t1
    beqz t1, 2f
    ld t1, 136(sp)
    fscsr t1
    .irp n,0,1,2,3,4,5,6,7,8,9,10,11
        fld fs\n, 144+8*\n(sp)
    .endr
2:
    csrw sstatus, t0
    .irp n,0,1,2,3,4,5,6,7,8,9,10,11
        ld s\n, 24+8*\n(sp)
    .endr
    ld ra, 0(sp)
    ld gp, 8(sp)
    ld tp, 16(sp)
    csrr a0, scause
    csrr a1, stval
    addi sp, sp, 256
    ret

.Lsupervisor:
    csrrw t6, sscratch, zero
    addi sp, sp, -416
    sd ra, 0(sp)
    .irp n,0,1,2,3,4,5,6
        sd t\n, 8+8*\n(sp)
    .endr
    .irp n,0,1,2,3,4,5,6,7
        sd a\n, 64+8*\n(sp)
    .endr
    csrr a0, scause
    csrr a1, stval
    csrr a2, sepc
    sd a2, 128(sp)
    csrr t0, sstatus
    sd t0, 136(sp)
    li t1, 0x6000
    and t0, t0, t1
    beqz t0, 3f
    .irp n,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31
        fsd f\n, 144+8*\n(sp)
    .endr
    frcsr t0
    sd t0, 400(sp)
3:  call focos_kernel_trap
    ld t0, 136(sp)
    li t1, 0x6000
    and t1, t0, t1
    beqz t1, 4f
    .irp n,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31
        fld f\n, 144+8*\n(sp)
    .endr
    ld t1, 400(sp)
    fscsr t1
4:  csrw sstatus, t0
    ld t0, 128(sp)
    csrw sepc, t0
    .irp n,0,1,2,3,4,5,6
        ld t\n, 8+8*\n(sp)
    .endr
    .irp n,0,1,2,3,4,5,6,7
        ld a\n, 64+8*\n(sp)
    .endr
    ld ra, 0(sp)
    addi sp, sp, 416
    sret
