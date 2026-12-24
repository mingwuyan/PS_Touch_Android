package com.cyberlink.photodirector.jniproxy;

/** 仅声明 PhotoDirector 原版 libCommon.so 中智能抠图所需的 CImageBuffer JNI 入口。 */
public class CommonJNI {
    static {
        System.loadLibrary("Common");
    }

    public static final native long new_CImageBuffer__SWIG_1();
    public static final native void delete_CImageBuffer(long j10);
    public static final native boolean CImageBuffer_AttachAndroidBitmap(long j10, Object obj, Object bitmap);
    public static final native boolean CImageBuffer_DetachAndroidBitmap(long j10, Object obj);
    public static final native long CImageBuffer_GetWidth(long j10, Object obj);
    public static final native long CImageBuffer_GetHeight(long j10, Object obj);
}
