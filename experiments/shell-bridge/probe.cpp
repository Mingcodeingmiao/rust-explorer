// Explicit system-API probe for an owned fixture, without association writes.
#include "ComSupport.h"
#include <shlobj.h>
#include <exdisp.h>
#include <propvarutil.h>
#include <cstdio>
#include <string>
#include <string_view>

int wmain(int argc, wchar_t** argv) {
    if (argc != 3 && argc != 4) return 2;
    const bool chromium = argc == 4 && std::wstring_view(argv[3]) == L"--chromium";
    const bool findOnly = argc == 4 && std::wstring_view(argv[3]) == L"--find-only";
    if (argc == 4 && !chromium && !findOnly) return 2;
    auto hr = OleInitialize(nullptr);
    if (FAILED(hr)) return 3;
    IShellWindows* windows = nullptr;
    PIDLIST_ABSOLUTE folder = nullptr, item = nullptr;
    std::wstring directory = argv[1];
    // Chromium parses a directory with a trailing separator and passes an
    // absolute item PIDL. The original probe uses a relative child PIDL.
    if (chromium && !directory.empty() && directory.back() != L'\\') directory += L'\\';
    ComPtr<IShellFolder> desktop;
    if (chromium && FAILED(SHGetDesktopFolder(desktop.put()))) return 4;
    const auto parse = [&](std::wstring path, PIDLIST_ABSOLUTE* pidl) {
        return chromium ? desktop->ParseDisplayName(nullptr, nullptr, path.data(), nullptr, pidl, nullptr)
                        : SHParseDisplayName(path.c_str(), nullptr, pidl, 0, nullptr);
    };
    hr=parse(directory, &folder);
    if (FAILED(hr)) return 4;
    hr=parse(argv[2], &item);
    if (FAILED(hr)) return 5;
    if (SUCCEEDED(CoCreateInstance(CLSID_ShellWindows,nullptr,CLSCTX_ALL,IID_IShellWindows,reinterpret_cast<void**>(&windows)))) {
        long count=0; windows->get_Count(&count); std::printf("COUNT %ld\n",count);
        for (long index=0; index<count; ++index) {
            LocalVariant key; key.vt=VT_I4; key.lVal=index;
            IDispatch* object=nullptr;
            if (SUCCEEDED(windows->Item(key,&object)) && object) {
                IWebBrowserApp* browser=nullptr;
                if (SUCCEEDED(object->QueryInterface(IID_IWebBrowserApp,reinterpret_cast<void**>(&browser)))) {
                    SHANDLE_PTR window=0; browser->get_HWND(&window);
                    std::printf("ITEM %ld HWND=%lld\n",index,static_cast<long long>(window)); browser->Release();
                }
                object->Release();
            }
        }
        for (int type : {SWC_EXPLORER,SWC_BROWSER}) {
            LocalVariant path, empty;
            InitVariantFromBuffer(folder,ILGetSize(folder),&path);
            long hwnd=0;
            IDispatch* dispatch=nullptr;
            hr=windows->FindWindowSW(&path,&empty,type,&hwnd,SWFO_NEEDDISPATCH | SWFO_INCLUDEPENDING,&dispatch);
            std::printf("FIND class=%d hr=%08lx hwnd=%ld dispatch=%d\n",type,static_cast<unsigned long>(hr),hwnd,dispatch != nullptr);
            if (dispatch) dispatch->Release();
        }
        windows->Release();
    }
    if (!findOnly) {
        PCUITEMID_CHILD child=chromium ? item : ILFindLastID(item);
        hr=SHOpenFolderAndSelectItems(folder,1,&child,0);
        std::printf("SHOpenFolderAndSelectItems=%08lx\n",static_cast<unsigned long>(hr));
    }
    CoTaskMemFree(item); CoTaskMemFree(folder); OleUninitialize();
    return FAILED(hr) ? 6 : 0;
}
